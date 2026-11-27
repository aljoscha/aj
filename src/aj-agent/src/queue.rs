//! What waits for an agent: the prompts a host accepted while the agent was
//! busy, and the notifications of its ended background tasks.
//!
//! The session's store owns what waits (see
//! [`crate::store::SessionStore`]). An agent holds no queue. At a drain
//! point it asks the store to take what waits for it, and the store answers
//! with the message each item became, already stored. This module holds the
//! plain values the store and its callers pass around, and the rules for
//! changing an agent's pending input.
//!
//! A prompt to an idle agent does not wait: its turn stores it as its
//! first message. Input for a busy agent is of one of two kinds, which
//! differ in *when* the agent takes it:
//!
//! - **Steering** is taken mid-turn, right after the current tool batch
//!   and before the next inference.
//! - **Follow-up** is taken at the top of the agent's next turn, which
//!   the host starts with a wake.
//!
//! Each agent has **one pending input of one kind**: an edit coalesces
//! into it, text joined by a newline (see [`QueueEdit::apply`]). This holds
//! for an idle agent too. A prompt to an agent that already has a pending
//! input, one a reopened session found for example, joins it and is
//! delivered with it.
//!
//! Each waiting item has a stable id that becomes the id of the transcript
//! message it is delivered as. A store retires its saved copy in the
//! commit that appends the message, so the item is delivered once.

use std::sync::{Arc, Mutex};

use aj_models::types::{Message, UserContent, UserMessage};

use crate::message::AgentMessage;

/// Which queue a pending message lives in, and thus when the agent
/// delivers it. See the module docs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PendingKind {
    /// Delivered at the top of the agent's next turn.
    FollowUp,
    /// Injected mid-turn, right after the current tool batch.
    Steering,
}

/// A pending user message and the id its transcript message will carry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingInput {
    pub id: String,
    /// The content of the user message this becomes: its text and any
    /// attachments, in the order they were sent.
    pub content: Vec<UserContent>,
}

impl PendingInput {
    /// A new input under a fresh id.
    pub fn new(content: Vec<UserContent>) -> Self {
        Self {
            id: format!("{:032x}", rand::random::<u128>()),
            content,
        }
    }

    /// The message's text: its text blocks, joined by newlines.
    pub fn text(&self) -> String {
        let mut text = String::new();
        for block in &self.content {
            if let UserContent::Text(part) = block {
                append_line(&mut text, &part.text);
            }
        }
        text
    }

    /// Whether the message carries anything but text.
    pub fn has_attachments(&self) -> bool {
        let is_text = |block: &UserContent| matches!(block, UserContent::Text(_));
        !self.content.iter().all(is_text)
    }

    /// Add `content` to the end of the message. Text that follows text
    /// joins it on a new line, so text-only edits keep one text block.
    fn append(&mut self, content: &[UserContent]) {
        let mut more = content.iter();
        if let (Some(UserContent::Text(last)), Some(UserContent::Text(first))) =
            (self.content.last_mut(), content.first())
        {
            append_line(&mut last.text, &first.text);
            more.next();
        }
        self.content.extend(more.cloned());
    }

    /// The user message this input is delivered as, carrying its id.
    pub fn into_message(self) -> AgentMessage {
        let mut message = AgentMessage::wire(Message::User(UserMessage::new(self.content)));
        message.set_id(self.id);
        message
    }
}

/// One change to an agent's pending message (see [`QueueEdit::apply`]).
#[derive(Clone, Copy, Debug)]
pub enum QueueEdit<'a> {
    /// Append content without changing the message's kind, creating a
    /// follow-up if nothing is pending. This is a prompt: to a busy agent
    /// it waits for the turn to end, to an idle one for the wake that
    /// follows. Sending more never escalates an existing message to
    /// steering.
    FollowUp(&'a [UserContent]),
    /// Append text and make the message steering.
    Steer(&'a str),
    /// Make a pending follow-up steering, with no new text.
    Promote,
    /// Remove the message.
    Withdraw,
}

impl QueueEdit<'_> {
    /// Apply this edit to an agent's pending input. Returns the input the
    /// agent has afterwards and the text a withdrawal removed. The input
    /// keeps its id through every edit.
    pub fn apply(
        self,
        pending: Option<(PendingKind, PendingInput)>,
    ) -> (Option<(PendingKind, PendingInput)>, Option<String>) {
        match (self, pending) {
            (QueueEdit::FollowUp(content), Some((kind, mut input))) => {
                input.append(content);
                (Some((kind, input)), None)
            }
            (QueueEdit::FollowUp(content), None) => {
                let input = PendingInput::new(content.to_vec());
                (Some((PendingKind::FollowUp, input)), None)
            }
            (QueueEdit::Steer(text), pending) => {
                let mut input = match pending {
                    Some((_, input)) => input,
                    None => PendingInput::new(vec![]),
                };
                input.append(&[UserContent::text(text)]);
                (Some((PendingKind::Steering, input)), None)
            }
            (QueueEdit::Promote, pending) => {
                let promoted = pending.map(|(_, input)| (PendingKind::Steering, input));
                (promoted, None)
            }
            (QueueEdit::Withdraw, pending) => (None, pending.map(|(_, input)| input.text())),
        }
    }
}

/// One thing that waits for an agent.
#[derive(Clone, Debug)]
pub enum Waiting {
    /// Input a host accepted while the agent was busy.
    Input(PendingKind, PendingInput),
    /// The notification of an ended background task, as the message it is
    /// delivered as.
    TaskNotification(AgentMessage),
}

impl Waiting {
    /// The id of the message this becomes.
    pub fn id(&self) -> &str {
        match self {
            Waiting::Input(_, input) => &input.id,
            Waiting::TaskNotification(message) => message.id(),
        }
    }

    /// The message this is delivered as, under its id.
    pub fn into_message(self) -> AgentMessage {
        match self {
            Waiting::Input(_, input) => input.into_message(),
            Waiting::TaskNotification(message) => message,
        }
    }
}

/// Which waiting items a drain point takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitingKind {
    TaskNotification,
    Input(PendingKind),
}

/// Everything that waits for one agent, oldest first. A plain value: a
/// store answers with a copy of what it holds.
#[derive(Clone, Debug, Default)]
pub struct WaitingList(Vec<Waiting>);

impl WaitingList {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &Waiting> {
        self.0.iter()
    }

    /// The oldest item a drain of `kind` takes.
    pub fn next(&self, kind: WaitingKind) -> Option<&Waiting> {
        self.0.iter().find(|item| match item {
            Waiting::TaskNotification(_) => kind == WaitingKind::TaskNotification,
            Waiting::Input(of, _) => kind == WaitingKind::Input(*of),
        })
    }

    /// The agent's pending input: the one an edit changes.
    pub fn input(&self) -> Option<(PendingKind, PendingInput)> {
        self.0.iter().find_map(|item| match item {
            Waiting::Input(kind, input) => Some((*kind, input.clone())),
            Waiting::TaskNotification(_) => None,
        })
    }

    /// How many task notifications wait.
    pub fn notifications(&self) -> usize {
        let is_notification = |item: &&Waiting| matches!(item, Waiting::TaskNotification(_));
        self.0.iter().filter(is_notification).count()
    }

    /// The waiting input as the user messages it becomes, steering and
    /// follow-up, which is the payload of
    /// [`crate::events::AgentEvent::QueueUpdate`].
    pub fn queued(&self) -> (Vec<AgentMessage>, Vec<AgentMessage>) {
        let of = |kind: PendingKind| {
            let messages = self.0.iter().filter_map(move |item| match item {
                Waiting::Input(of, input) if *of == kind => Some(input.clone().into_message()),
                _ => None,
            });
            messages.collect()
        };
        (of(PendingKind::Steering), of(PendingKind::FollowUp))
    }

    /// Hold `item`. One held under the same id keeps its place and is
    /// replaced. Any other goes to the end.
    pub fn put(&mut self, item: Waiting) {
        match self.0.iter_mut().find(|held| held.id() == item.id()) {
            Some(held) => *held = item,
            None => self.0.push(item),
        }
    }

    /// Let go of the item with this id, if one is held.
    pub fn remove(&mut self, id: &str) {
        self.0.retain(|item| item.id() != id);
    }
}

/// Context the host wants an agent to read before its next inference, a
/// goal's state for example. It is not input: it wakes nobody, is not
/// stored while it waits, and only the latest is delivered. Clones share
/// one slot.
#[derive(Clone, Default)]
pub struct ContextHint(Arc<Mutex<Option<String>>>);

impl ContextHint {
    /// Replace or clear the hint.
    pub fn set(&self, text: Option<String>) {
        *self.0.lock().expect("context hint mutex poisoned") = text;
    }

    pub(crate) fn take(&self) -> Option<String> {
        self.0.lock().expect("context hint mutex poisoned").take()
    }
}

/// Newline-join `text` onto `buf`, leaving `buf` untouched-but-equal
/// to `text` when it was empty.
fn append_line(buf: &mut String, text: &str) {
    if !buf.is_empty() {
        buf.push('\n');
    }
    buf.push_str(text);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::AgentMessageKind;

    type Pending = Option<(PendingKind, PendingInput)>;

    fn follow_up(pending: Pending, text: &str) -> Pending {
        QueueEdit::FollowUp(&[UserContent::text(text)])
            .apply(pending)
            .0
    }

    fn steer(pending: Pending, text: &str) -> Pending {
        QueueEdit::Steer(text).apply(pending).0
    }

    fn shown(pending: &Pending) -> (PendingKind, String) {
        let (kind, input) = pending.as_ref().expect("an input is pending");
        (*kind, input.text())
    }

    #[test]
    fn a_follow_up_coalesces_and_keeps_the_kind() {
        let pending = follow_up(follow_up(None, "first"), "second");
        assert_eq!(
            shown(&pending),
            (PendingKind::FollowUp, "first\nsecond".into())
        );
        let pending = follow_up(steer(None, "steer"), "more");
        assert_eq!(
            shown(&pending),
            (PendingKind::Steering, "steer\nmore".into())
        );
    }

    #[test]
    fn steering_escalates_a_follow_up() {
        let pending = steer(follow_up(None, "first"), "now urgent");
        assert_eq!(
            shown(&pending),
            (PendingKind::Steering, "first\nnow urgent".into())
        );
    }

    #[test]
    fn promote_makes_a_follow_up_steering_and_nothing_out_of_nothing() {
        let (pending, _) = QueueEdit::Promote.apply(follow_up(None, "later"));
        assert_eq!(shown(&pending), (PendingKind::Steering, "later".into()));
        assert_eq!(QueueEdit::Promote.apply(None), (None, None));
    }

    #[test]
    fn a_withdrawal_returns_the_text_and_leaves_nothing() {
        let (pending, taken) = QueueEdit::Withdraw.apply(steer(None, "yank me"));
        assert_eq!((pending, taken.as_deref()), (None, Some("yank me")));
        assert_eq!(QueueEdit::Withdraw.apply(None), (None, None));
    }

    /// A prompt keeps its blocks in order. One that joins a pending
    /// input keeps that input's id and kind, and only text that follows
    /// text is joined into one block.
    #[test]
    fn a_prompt_with_an_attachment_joins_the_pending_input() {
        let image = UserContent::image("aGk=", "image/png");
        let pending = steer(None, "restored");
        let id = pending.as_ref().unwrap().1.id.clone();
        let prompt = [UserContent::text("look"), image.clone()];
        let (pending, _) = QueueEdit::FollowUp(&prompt).apply(pending);
        let (kind, input) = follow_up(pending, "and this").unwrap();

        assert_eq!((kind, input.id.as_str()), (PendingKind::Steering, &*id));
        let expected = [
            UserContent::text("restored\nlook"),
            image,
            UserContent::text("and this"),
        ];
        assert_eq!(input.content, expected);
        assert!(input.has_attachments());
        assert_eq!(input.text(), "restored\nlook\nand this");
        let delivered = input.into_message();
        assert_eq!(delivered.id(), id);
        let AgentMessageKind::Wire(Message::User(user)) = &delivered.kind else {
            panic!("a user message");
        };
        assert_eq!(user.content, expected);
    }

    /// A list answers each drain with its oldest item of that kind, and a
    /// replaced item keeps its place.
    #[test]
    fn a_list_keeps_arrival_order_per_kind() {
        let notice =
            |text: &str| Waiting::TaskNotification(AgentMessage::internal_context(text.into()));
        let (first, second) = (notice("one"), notice("two"));
        let input = follow_up(None, "typed").unwrap().1;
        let mut list = WaitingList::default();
        list.put(first.clone());
        list.put(Waiting::Input(PendingKind::FollowUp, input.clone()));
        list.put(second.clone());

        let next = |list: &WaitingList, kind| list.next(kind).map(|item| item.id().to_owned());
        assert_eq!(list.notifications(), 2);
        assert_eq!(
            next(&list, WaitingKind::TaskNotification).as_deref(),
            Some(first.id())
        );
        assert_eq!(next(&list, WaitingKind::Input(PendingKind::Steering)), None);
        list.put(Waiting::Input(PendingKind::Steering, input.clone()));
        let (steering, follow_up) = list.queued();
        assert_eq!((steering.len(), follow_up.len()), (1, 0));
        assert_eq!(steering[0].id(), input.id);

        list.remove(first.id());
        assert_eq!(
            next(&list, WaitingKind::TaskNotification).as_deref(),
            Some(second.id())
        );
        assert_eq!(list.input(), Some((PendingKind::Steering, input)));
    }
}
