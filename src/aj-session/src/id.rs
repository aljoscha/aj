//! The session-id grammar the store guarantees and callers may rely on.
//!
//! A session id is a key in the database and a filename stem: it becomes
//! `<sessions_dir>/locks/<id>.lock` for the advisory lock, and
//! `<sessions_dir>/<id>.jsonl` during explicit migration. An id that arrives from outside this process must
//! therefore be checked before it becomes a path, or a peer could name a file
//! outside the store, and taking a lock would create the directories to go
//! with it.
//!
//! Every store entry point that accepts an id from a caller enforces this:
//! [`ProjectSessions::session_metadata`],
//! [`SessionLog::resume`], and the lock path itself, which is the one
//! join whose callers do not already hold an enumerated id.
//!
//! [`ProjectSessions::session_metadata`]: crate::persistence::ProjectSessions::session_metadata
//! [`SessionLog::resume`]: crate::log::SessionLog::resume

/// Longest session id the store accepts.
///
/// Leave room for legacy names and file extensions.
const MAX_LEN: usize = 128;

/// Whether `id` is a well-formed session id.
///
/// The grammar is non-empty, at most [`MAX_LEN`] bytes, ASCII alphanumerics
/// plus `-` and `_`. That admits every id [`SessionLog::create`] mints
/// (a canonical UUIDv7) and rules
/// out path traversal categorically rather than by enumerating the sequences
/// that would be dangerous: with no `.`, no `/` and no `\` in the alphabet,
/// there is no `..`, no separator, and no second extension to smuggle.
///
/// [`SessionLog::create`]: crate::log::SessionLog::create
pub fn is_valid_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_LEN
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lock::SessionLock;
    use crate::log::{SessionError, SessionLog};
    use crate::persistence::ProjectSessions;

    /// Whatever the minting path produces is, by construction, a valid id.
    #[test]
    fn a_minted_id_is_valid() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        for _ in 0..4 {
            let log = SessionLog::create(&persistence).expect("create");
            assert!(
                is_valid_session_id(log.session_id()),
                "minted {:?} is not a valid id",
                log.session_id(),
            );
        }
    }

    #[test]
    fn the_collision_suffix_is_valid() {
        assert!(is_valid_session_id("2026-08-06-10-15-30-123"));
        assert!(is_valid_session_id("2026-08-06-10-15-30-123_7"));
    }

    /// Nothing that could leave the sessions directory, or name a file in it
    /// that is not a log, gets through.
    #[test]
    fn traversal_and_separators_are_rejected() {
        for id in [
            "",
            ".",
            "..",
            "../secrets",
            "a/b",
            "a\\b",
            "/etc/passwd",
            "session.jsonl",
            ".hidden",
            "with space",
            "quote\"",
            "null\0byte",
            "newline\n",
            "unicode-é",
        ] {
            assert!(!is_valid_session_id(id), "{id:?} should be rejected");
        }
    }

    /// The bound is part of the grammar, so an id one byte over it is not a
    /// session id however well formed the rest of it is.
    #[test]
    fn an_overlong_id_is_rejected() {
        assert!(is_valid_session_id(&"a".repeat(MAX_LEN)));
        assert!(!is_valid_session_id(&"a".repeat(MAX_LEN + 1)));
    }

    /// The grammar defends nothing on its own, so this pins the entry points
    /// this module names: each refuses an id outside the grammar instead of
    /// resolving the path it would name.
    ///
    /// A refusal and an empty store are the same answer from the outside, so
    /// the fixture plants a real file where the traversal would land and an
    /// identical one where a valid id lands. The valid id draws a positive
    /// answer out of every entry point below, which is what makes the negative
    /// answer beside it evidence of a check rather than of an empty directory.
    #[test]
    fn the_entry_points_this_module_names_refuse_an_id_outside_the_grammar() {
        // The store sits one level down, so `../escaped` still lands inside
        // the temp dir rather than somewhere a test has no business writing.
        let dir = tempfile::TempDir::new().expect("temp dir");
        let sessions = dir.path().join("sessions");
        std::fs::create_dir_all(&sessions).expect("the store");
        let persistence = ProjectSessions::new(sessions.clone());

        let mut log = SessionLog::create(&persistence).unwrap();
        log.set_system_prompt("sys".into()).unwrap();
        log.append(
            aj_agent::events::AgentId::Main,
            crate::LogEntryKind::Message {
                message: aj_agent::message::AgentMessage::wire(aj_models::types::Message::User(
                    aj_models::types::UserMessage::text("hello"),
                )),
            },
        )
        .unwrap();
        let control = log.session_id().to_string();
        drop(log);
        std::fs::write(dir.path().join("escaped.jsonl"), b"").expect("a log outside the store");
        assert!(
            dir.path().join("escaped.jsonl").is_file(),
            "the traversal target is really there",
        );

        assert!(
            persistence
                .session_metadata(&control)
                .expect("stat")
                .is_some(),
        );
        SessionLog::resume(&persistence, &control).expect("the control log resumes");
        drop(
            SessionLock::try_acquire(&persistence, &control, "host-under-test")
                .expect("acquire")
                .expect("the control id locks"),
        );

        for id in ["../escaped", "..", "", "with/slash"] {
            assert!(!is_valid_session_id(id), "{id:?} is outside the grammar");
            assert!(
                persistence
                    .session_metadata(id)
                    .expect("a rejected id is not a failure")
                    .is_none(),
                "session_metadata resolved {id:?} to a file",
            );
            assert!(
                matches!(
                    SessionLog::resume(&persistence, id),
                    Err(SessionError::InvalidSessionId(named)) if named == id,
                ),
                "resume opened the file {id:?} names",
            );
            assert!(
                matches!(
                    SessionLock::try_acquire(&persistence, id, "host-under-test"),
                    Err(SessionError::InvalidSessionId(named)) if named == id,
                ),
                "try_acquire built a lock path for {id:?}",
            );
        }
    }
}
