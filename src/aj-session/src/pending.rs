//! Durable pending work: accepted user input and task notifications
//! that were not yet delivered.
//!
//! Each item is a row saved under the id of the entry it becomes. The
//! append that delivers the entry removes the row in the same
//! transaction, so a host that ends at any point leaves the item either
//! pending or delivered, never both and never neither.
//!
//! Pending work belongs to the thread of the agent it is for: the one
//! the main agent is on, a sub-agent's own for that sub-agent. The main
//! agent has none on a draft, a session or branch the store does not have.
//! Its first input there creates the thread and is saved with it, in one
//! transaction (see [`crate::SessionLog::edit_input`]). So every save here
//! finds a thread, and one that does not is an error, not a state to wait
//! out.
//!
//! # Who holds what waits
//!
//! The session's write connection holds what waits for the agents of this
//! host, by thread (see [`crate::log::Held`]). It reads
//! the session's rows once, when the session is opened. From then on every
//! write of a row goes through that connection, which changes what it
//! holds after the commit and never before. Nothing else in the host keeps
//! a copy: an agent asks [`crate::Journal`] what waits for it and takes it
//! from there, and a host edits an input through the same owner.
//!
//! A save or a withdrawal the database was too busy to take changed nothing
//! and reports [`SessionError::is_busy`].
//!
//! # How an input's content is stored
//!
//! The `body` column is text. A message that is one block of text is stored
//! as that text. Any other message, one with an attachment for example, is
//! stored as [`CONTENT_MARK`] followed by its content blocks as JSON. A
//! text that itself starts with the mark is stored the second way, so the
//! two forms cannot be confused.

use aj_agent::events::AgentId;
use aj_agent::message::AgentMessage;
use aj_agent::queue::{PendingInput, PendingKind, Waiting};
use aj_models::types::UserContent;

use crate::SessionError;
use crate::sqlite::{PendingRow, SqliteError};

/// What starts the body of a saved input that is stored as content blocks
/// (see the module docs). A line feed, which no trimmed text starts with.
const CONTENT_MARK: &str = "\n";

/// The row `item` is saved as (see the module docs).
pub(crate) fn row(item: &Waiting) -> Result<PendingRow, SqliteError> {
    Ok(match item {
        Waiting::Input(kind, input) => PendingRow {
            id: input.id.clone(),
            kind: match kind {
                PendingKind::Steering => "steering".into(),
                PendingKind::FollowUp => "follow_up".into(),
            },
            body: input_body(&input.content)?,
        },
        Waiting::TaskNotification(notification) => PendingRow {
            id: notification.id().to_owned(),
            kind: "task_notification".into(),
            body: serde_json::to_string(notification)?,
        },
    })
}

/// What a stored row holds. `None` for a row this build cannot decode,
/// which is skipped rather than blocking the session.
pub(crate) fn waiting(row: PendingRow) -> Option<Waiting> {
    match row.kind.as_str() {
        "task_notification" => match serde_json::from_str::<AgentMessage>(&row.body) {
            Ok(mut message) => {
                message.set_id(row.id);
                Some(Waiting::TaskNotification(message))
            }
            Err(error) => {
                tracing::warn!("skipping an unreadable saved task notification: {error}");
                None
            }
        },
        kind => {
            let kind = if kind == "steering" {
                PendingKind::Steering
            } else {
                PendingKind::FollowUp
            };
            match input_content(row.body) {
                Ok(content) => {
                    let input = PendingInput {
                        id: row.id,
                        content,
                    };
                    Some(Waiting::Input(kind, input))
                }
                Err(error) => {
                    tracing::warn!("skipping an unreadable saved input: {error}");
                    None
                }
            }
        }
    }
}

/// The `body` an input's content is stored as.
fn input_body(content: &[UserContent]) -> Result<String, serde_json::Error> {
    match content {
        [UserContent::Text(only)] if !only.text.starts_with(CONTENT_MARK) => Ok(only.text.clone()),
        blocks => Ok(format!("{CONTENT_MARK}{}", serde_json::to_string(blocks)?)),
    }
}

/// The content a stored `body` holds.
fn input_content(body: String) -> Result<Vec<UserContent>, serde_json::Error> {
    match body.strip_prefix(CONTENT_MARK) {
        Some(blocks) => serde_json::from_str(blocks),
        None => Ok(vec![UserContent::text(body)]),
    }
}

impl crate::log::StoreHandle {
    /// Save `item` as waiting for `owner`, then hold it as waiting. An
    /// item saved earlier under the same id is replaced and keeps its
    /// place. One that was delivered meanwhile is not saved. An owner
    /// without a thread is an error (see the module docs).
    ///
    /// An input is only saved under the log lock (see
    /// [`crate::SessionLog::edit_input`]), which is what keeps an edit
    /// from landing between a drain's read of the input and its commit.
    pub(crate) fn save_pending(&self, owner: AgentId, item: Waiting) -> Result<(), SessionError> {
        let owner = self.held().owner(owner)?;
        self.save_pending_for(owner, item)
    }

    pub(crate) fn save_pending_for(
        &self,
        owner: (AgentId, i64),
        item: Waiting,
    ) -> Result<(), SessionError> {
        let row = row(&item)?;
        let id = &self.session_id;
        let saved = self.writable()?.save_pending(id, owner, &row)?;
        if let Some(thread) = saved {
            self.held().hold(thread, item);
        }
        Ok(())
    }

    /// Drop the saved work with this id, as when the user withdraws a
    /// pending input. A session that is not stored has none.
    pub(crate) fn forget_pending(
        &self,
        thread: crate::sqlite::ThreadId,
        id: &str,
    ) -> Result<(), SessionError> {
        if !self.stored {
            return Ok(());
        }
        let session = &self.session_id;
        self.writable()?.delete_pending(session, thread, id)?;
        self.held().let_go(thread, id);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Text is stored as itself. Everything else round-trips through the
    /// marked form, a text that starts with the mark included.
    #[test]
    fn an_input_body_reads_back_as_the_content_it_was_written_from() {
        let read = |content: &[UserContent]| {
            let body = input_body(content).expect("a body");
            (body.clone(), input_content(body).expect("content"))
        };

        let (body, content) = read(&[UserContent::text("plain { \"text\" }")]);
        assert_eq!(body, "plain { \"text\" }");
        assert_eq!(content, [UserContent::text("plain { \"text\" }")]);

        let attached = [
            UserContent::text("look"),
            UserContent::image("aGk=", "image/png"),
            UserContent::text("<file>a</file>"),
        ];
        let (body, content) = read(&attached);
        assert!(body.starts_with(CONTENT_MARK), "{body:?}");
        assert_eq!(content, attached);

        let marked = [UserContent::text("\n[] looks like the marked form")];
        let (body, content) = read(&marked);
        assert_ne!(body, "\n[] looks like the marked form");
        assert_eq!(content, marked);
    }
}
