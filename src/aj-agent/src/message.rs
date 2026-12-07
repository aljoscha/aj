//! Agent-level transcript entries.
//!
//! `AgentMessage` is the unit of the agent's in-memory transcript: the
//! input shape for `Agent::seed_session` and the output shape for
//! `Agent::messages()`. It wraps wire-level [`Message`]s behind an enum
//! so the transcript can also hold agent-only entries (UI-only
//! annotations, tool batches, system-prompt anchors) that are not valid
//! wire messages, without those leaking into the event protocol.
//!
//! [`AgentMessageKind`] is the forward-compat seam: an agent-only entry
//! becomes a new variant. [`AgentMessageKind::TaskNotification`] is one
//! such entry: a background task's task notification, stored as typed
//! data and framed into a wire user message only when it projects onto
//! the provider (see [`AgentMessage::to_projected_wire`]). Every
//! persistence and projection-to-LLM call site matches exhaustively on
//! the enum, so adding a variant forces each consumer to decide how to
//! handle it.

use std::borrow::Cow;

use aj_models::types::{Message, UserMessage};
use serde::{Deserialize, Serialize};

use crate::tool::{TASK_NOTIFICATION_CLOSE_TAG, TASK_NOTIFICATION_OPEN_TAG};

/// A single entry in the agent's transcript.
///
/// On-disk shape is the inner [`AgentMessageKind`] flattened: the
/// transparent struct wrapper plus `#[serde(untagged)]` on the enum
/// mean a `Wire(Message)` value serializes as bare wire-message JSON
/// (`{"role": "user", ...}`), with no extra `kind` discriminator on
/// the line. This matches the shape an LLM SDK expects when the
/// `message` field of a session entry is read back.
///
/// The wrapper exists as a forward-compat seam: when we add agent-only
/// transcript content that isn't a wire message (e.g. compaction
/// summaries, sub-agent result summaries, UI-only annotations), they
/// land as additional [`AgentMessageKind`] variants. Disambiguation
/// stays implicit in the payload shape. Each new variant must be
/// distinguishable from `Message` by its own discriminator field
/// (typically a distinct `role` value), so `untagged` deserialization
/// can pick the right variant without an outer tag.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AgentMessage {
    /// In-memory unique id, minted at construction. Never serialized:
    /// `#[serde(skip)]` keeps the wire-JSON shape (a bare [`Message`])
    /// intact, which is a locked on-disk contract, and `#[serde(transparent)]`
    /// still sees exactly one serialized field (`kind`). A deserialized
    /// `AgentMessage` therefore has an empty id until a consumer backfills
    /// it. The log adopts this id as the entry id for message entries and
    /// backfills it from the entry id on resume.
    #[serde(skip)]
    id: String,
    /// Categorized payload. See [`AgentMessageKind`].
    pub kind: AgentMessageKind,
}

impl AgentMessage {
    /// Wrap a wire [`Message`] as an [`AgentMessage`], minting a fresh id.
    ///
    /// This is the single choke point where message ids are minted: every
    /// other constructor routes through here. The id is a 128-bit random
    /// hex token, wide enough that collisions are negligible without a
    /// central registry to check against.
    pub fn wire(message: Message) -> Self {
        Self {
            id: format!("{:032x}", rand::random::<u128>()),
            kind: AgentMessageKind::Wire(message),
        }
    }

    /// The message's unique id. Empty for a message deserialized outside
    /// the log's backfill path (see [`AgentMessage::set_id`]).
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Set the message's id. Whoever reads a stored entry gives its
    /// message the entry's id this way, and a waiting item gives the
    /// message it becomes its own.
    ///
    /// Setting an empty id would break the non-empty `message_id` contract
    /// that the reducer and branch operations depend on.
    pub fn set_id(&mut self, id: String) {
        self.id = id;
    }

    /// Wrap a [`TaskNotification`] as an [`AgentMessage`], minting a
    /// fresh id like [`AgentMessage::wire`].
    pub fn task_notification(notification: TaskNotification) -> Self {
        Self {
            id: format!("{:032x}", rand::random::<u128>()),
            kind: AgentMessageKind::TaskNotification(notification),
        }
    }

    /// Audit a nested tool call or result without adding it to model context.
    /// `message` is an assistant message with one tool call, or its tool result.
    pub fn tool_activity(cell_id: String, message: Message) -> Self {
        Self {
            id: format!("{:032x}", rand::random::<u128>()),
            kind: AgentMessageKind::ToolActivity(ToolActivity {
                tag: ToolActivityTag::ToolActivity,
                cell_id,
                message,
            }),
        }
    }

    /// Application steering, distinct from editable user input.
    pub fn internal_context(text: String) -> Self {
        Self::internal_context_with_notice(text, None)
    }

    /// Host context with an optional transcript notice, separate from model input.
    pub fn internal_context_with_notice(text: String, notice: Option<String>) -> Self {
        Self {
            id: format!("{:032x}", rand::random::<u128>()),
            kind: AgentMessageKind::InternalContext(InternalContext {
                tag: ContextTag::InternalContext,
                text,
                notice,
            }),
        }
    }

    /// Borrow the wire [`Message`] this entry *literally stores*, or
    /// `None` for agent-only kinds that have no stored wire form.
    ///
    /// A [`AgentMessageKind::TaskNotification`] returns `None`: it is
    /// stored as typed data, not as a wire message. Callers that need
    /// the provider-facing projection want [`Self::to_projected_wire`]
    /// instead.
    pub fn as_stored_wire(&self) -> Option<&Message> {
        match &self.kind {
            AgentMessageKind::Wire(m) => Some(m),
            AgentMessageKind::TaskNotification(_)
            | AgentMessageKind::InternalContext(_)
            | AgentMessageKind::ToolActivity(_) => None,
        }
    }

    /// The wire [`Message`] the provider receives for this entry.
    ///
    /// A stored wire message projects as itself. A task notification
    /// frames the text supplied by `present` as a user message. Tool activity
    /// is audit-only and returns `None`, including when resumed from disk.
    pub fn to_projected_wire(&self, present: NotificationPresenter) -> Option<Message> {
        match &self.kind {
            AgentMessageKind::Wire(m) => Some(m.clone()),
            AgentMessageKind::ToolActivity(_) => None,
            AgentMessageKind::InternalContext(c) => {
                Some(Message::User(UserMessage::text(c.text.clone())))
            }
            AgentMessageKind::TaskNotification(n) => {
                let text = format!(
                    "{TASK_NOTIFICATION_OPEN_TAG}\n{}\n{TASK_NOTIFICATION_CLOSE_TAG}",
                    present(n),
                );
                Some(Message::User(UserMessage::text(text)))
            }
        }
    }

    /// Whether this entry contributes model context, independent of presentation.
    pub fn is_model_input(&self) -> bool {
        match &self.kind {
            AgentMessageKind::Wire(_)
            | AgentMessageKind::TaskNotification(_)
            | AgentMessageKind::InternalContext(_) => true,
            AgentMessageKind::ToolActivity(_) => false,
        }
    }
}

/// A nested tool's audit entry. The contained message is for display and replay,
/// never model input or editable user text.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolActivity {
    #[serde(rename = "role")]
    tag: ToolActivityTag,
    /// The execution cell that issued this nested call.
    pub cell_id: String,
    /// An assistant message with one tool call, or its tool result.
    pub message: Message,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
enum ToolActivityTag {
    #[serde(rename = "tool_activity")]
    ToolActivity,
}

/// A background task's task notification, stored as typed transcript
/// data rather than a tagged user message.
///
/// The full body is stored and displayed. A runtime presenter supplies model
/// text without changing this record.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TaskNotification {
    /// On-disk discriminator so untagged deserialization picks this
    /// over a wire [`Message`]. Serializes to exactly
    /// `"task_notification"`, a `role` value no wire message uses.
    #[serde(rename = "role")]
    tag: NotificationTag,
    /// Command line (bash) or task description (agent).
    pub label: String,
    /// What kind of work ran, for icon/label selection.
    pub kind: TaskNotificationKind,
    /// Terminal outcome.
    pub outcome: TaskOutcome,
    /// Pre-rendered notice body: exit status + output tail (bash) or
    /// the report (agent). Stored and displayed verbatim.
    pub body: String,
}

/// Pure, late-bound model presentation. Installed independently of executable
/// tools so stored notifications still present when their tool is disabled.
pub type NotificationPresenter = for<'a> fn(&'a TaskNotification) -> Cow<'a, str>;

impl TaskNotification {
    /// Present the full stored body without transformation.
    pub fn as_stored(&self) -> Cow<'_, str> {
        Cow::Borrowed(&self.body)
    }

    /// Build a notification from its already-rendered parts. The full body
    /// is stored verbatim; model presentation never rewrites it.
    pub fn new(
        label: String,
        kind: TaskNotificationKind,
        outcome: TaskOutcome,
        body: String,
    ) -> Self {
        Self {
            tag: NotificationTag::TaskNotification,
            label,
            kind,
            outcome,
            body,
        }
    }
}

/// On-disk `role` discriminator for [`TaskNotification`]. A unit enum
/// that accepts only `"task_notification"`, so a `role:"user"` line
/// never deserializes as a notification and vice versa.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
enum NotificationTag {
    #[serde(rename = "task_notification")]
    TaskNotification,
}

/// What kind of work a completed background task ran, for icon/label
/// selection.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TaskNotificationKind {
    Bash,
    Agent,
    CodeMode,
}

/// Terminal outcome of a completed background task.
///
/// Internally tagged (`status`) so a consumer always reads a
/// `status` field, with `code` present only for a failing exit.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum TaskOutcome {
    /// Exited 0 (bash) or completed (agent).
    Succeeded,
    /// A bash command ran to completion and exited non-zero (`code:
    /// Some`), or the task broke (`code: None`): signal kill, output
    /// capture failure, or a failed agent run.
    Failed { code: Option<i32> },
    /// Killed via `task_stop`, the TUI, or shutdown.
    Killed,
}

/// Variants of an [`AgentMessage`].
///
/// `#[serde(untagged)]` keeps the on-disk shape flat: each variant
/// writes its own payload directly with no outer discriminator. Each
/// variant carries its own `role` discriminator inside the payload so
/// `untagged` deserialization can disambiguate:
///
/// - [`AgentMessageKind::Wire`] serializes as a bare wire [`Message`]
///   (`{"role": "user", ...}`), with `role` one of `user` / `assistant`
///   / `tool_result`.
/// - [`AgentMessageKind::TaskNotification`] carries
///   `role:"task_notification"`, a value no wire message uses.
/// - [`AgentMessageKind::ToolActivity`] carries `role:"tool_activity"`,
///   with its display-only wire message nested under `message`.
///
/// `Wire` must stay first: `Message` is `#[serde(tag = "role")]`, so a
/// `role:"task_notification"` line fails to parse as `Wire` (unknown
/// role) and falls through to `TaskNotification`. The required `role`
/// discriminator on `TaskNotification` makes it reject a `role:"user"`
/// line, so both directions disambiguate on `role`.
///
/// Backward compatibility: legacy lines written before the untagged
/// format change carry a stray `"kind": "wire"` field. `Message` has no
/// `#[serde(deny_unknown_fields)]`, so the extra field is silently
/// ignored on read.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum AgentMessageKind {
    /// A wire-level message — user, assistant, or tool result.
    /// Projects directly onto the LLM context.
    Wire(Message),
    /// A background task's task notification. Stored as typed data,
    /// projected onto the wire as a framed user message (see
    /// [`AgentMessage::to_projected_wire`]).
    TaskNotification(TaskNotification),
    /// Host-provided steering, not user-authored text.
    InternalContext(InternalContext),
    /// Nested tool audit data, excluded from model context.
    ToolActivity(ToolActivity),
}

impl From<Message> for AgentMessage {
    fn from(message: Message) -> Self {
        Self::wire(message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aj_models::types::{TextContent, UserContent};

    #[test]
    fn internal_context_round_trips_distinct_from_user_input() {
        let message = AgentMessage::internal_context("host hint".into());
        assert!(!message.id().is_empty());
        let json = serde_json::to_value(&message).unwrap();
        assert_eq!(json["role"], "internal_context");
        assert!(json.get("notice").is_none());
        let restored: AgentMessage = serde_json::from_value(json).unwrap();
        assert!(matches!(
            restored.kind,
            AgentMessageKind::InternalContext(_)
        ));
        assert!(restored.as_stored_wire().is_none());
        assert!(matches!(
            restored.to_projected_wire(TaskNotification::as_stored),
            Some(Message::User(_))
        ));
    }

    #[test]
    fn internal_context_notice_is_persisted_but_not_projected_to_the_model() {
        let message = AgentMessage::internal_context_with_notice(
            "host hint".into(),
            Some("Continuing goal".into()),
        );
        let json = serde_json::to_value(&message).unwrap();
        assert_eq!(json["notice"], "Continuing goal");
        let restored: AgentMessage = serde_json::from_value(json).unwrap();
        assert!(
            matches!(&restored.kind, AgentMessageKind::InternalContext(context)
            if context.notice.as_deref() == Some("Continuing goal"))
        );
        let Some(Message::User(user)) = restored.to_projected_wire(TaskNotification::as_stored)
        else {
            panic!("context projects as user-role model input")
        };
        assert!(matches!(user.content.as_slice(), [UserContent::Text(text)]
            if text.text == "host hint"));
    }

    #[test]
    fn agent_message_round_trips_through_json() {
        // Lock the on-disk shape `aj-session` writes: a bare wire
        // [`Message`] payload nested under the entry's `message` key,
        // with no outer `kind` discriminator. The transparent struct
        // wrapper + `#[serde(untagged)]` on the kind enum together
        // flatten the wire variant down to its inner JSON.
        let msg = AgentMessage::from(Message::User(UserMessage {
            content: vec![UserContent::Text(TextContent {
                text: "hi".to_string(),
                text_signature: None,
            })],
            timestamp: 42,
        }));

        let json = serde_json::to_value(&msg).unwrap();
        assert_eq!(json["role"], "user");
        assert!(
            json.get("kind").is_none(),
            "wire variant must not emit a 'kind' tag: {json}"
        );

        let round_tripped: AgentMessage = serde_json::from_value(json).unwrap();
        match round_tripped.kind {
            AgentMessageKind::Wire(Message::User(u)) => {
                assert_eq!(u.timestamp, 42);
                assert_eq!(u.content.len(), 1);
            }
            other => panic!("expected Wire(User), got {other:?}"),
        }
    }

    #[test]
    fn agent_message_deserialize_tolerates_legacy_kind_tag() {
        // Lines written before the flattening change carry a stray
        // `"kind": "wire"` field. `Message` doesn't deny unknown
        // fields, so untagged deserialization sees the `role` tag,
        // picks `Wire(Message::User)`, and silently drops the extra
        // `kind` field. Persistence reads of pre-change thread files
        // depend on this.
        let legacy = serde_json::json!({
            "kind": "wire",
            "role": "user",
            "content": [{"type": "text", "text": "hi"}],
            "timestamp": 42,
        });

        let msg: AgentMessage = serde_json::from_value(legacy).expect("legacy line parses");
        match msg.kind {
            AgentMessageKind::Wire(Message::User(u)) => {
                assert_eq!(u.timestamp, 42);
                assert_eq!(u.content.len(), 1);
            }
            other => panic!("expected Wire(User), got {other:?}"),
        }
    }

    #[test]
    fn wire_mints_unique_nonempty_ids() {
        let make = || {
            AgentMessage::from(Message::User(UserMessage {
                content: vec![UserContent::Text(TextContent {
                    text: "hi".to_string(),
                    text_signature: None,
                })],
                timestamp: 0,
            }))
        };
        let a = make();
        let b = make();
        assert_eq!(a.id().len(), 32, "id is a 32-hex token");
        assert!(!a.id().is_empty());
        assert_ne!(a.id(), b.id(), "each construction mints a fresh id");
    }

    #[test]
    fn deserialized_message_has_empty_id_until_set() {
        let json = serde_json::json!({
            "role": "user",
            "content": [{"type": "text", "text": "hi"}],
            "timestamp": 0,
        });
        let mut msg: AgentMessage = serde_json::from_value(json).unwrap();
        assert!(msg.id().is_empty(), "id is skipped on the wire, so empty");
        msg.set_id("deadbeef".to_string());
        assert_eq!(msg.id(), "deadbeef");
    }

    #[test]
    fn task_notification_round_trips_through_json() {
        let msg = AgentMessage::task_notification(TaskNotification::new(
            "sleep 1".to_string(),
            TaskNotificationKind::Bash,
            TaskOutcome::Failed { code: Some(2) },
            "exit code 2".to_string(),
        ));

        let json = serde_json::to_value(&msg).unwrap();
        assert_eq!(json["role"], "task_notification");
        assert_eq!(json["label"], "sleep 1");
        assert_eq!(json["kind"], "bash");
        assert_eq!(json["outcome"]["status"], "failed");
        assert_eq!(json["outcome"]["code"], 2);

        let round_tripped: AgentMessage = serde_json::from_value(json).unwrap();
        match round_tripped.kind {
            AgentMessageKind::TaskNotification(n) => {
                assert_eq!(n.label, "sleep 1");
                assert_eq!(n.kind, TaskNotificationKind::Bash);
                assert_eq!(n.outcome, TaskOutcome::Failed { code: Some(2) });
                assert_eq!(n.body, "exit code 2");
            }
            other => panic!("expected TaskNotification, got {other:?}"),
        }
    }

    #[test]
    fn user_line_never_parses_as_task_notification() {
        // A `role:"user"` line must land on `Wire(User)`, never on the
        // notification variant, so a real prompt is never mistaken for
        // a harness notice.
        let json = serde_json::json!({
            "role": "user",
            "content": [{"type": "text", "text": "hi"}],
            "timestamp": 0,
        });
        let msg: AgentMessage = serde_json::from_value(json).unwrap();
        assert!(
            matches!(msg.kind, AgentMessageKind::Wire(Message::User(_))),
            "role:user must parse as Wire(User), got {:?}",
            msg.kind
        );
    }

    #[test]
    fn task_notification_line_never_parses_as_wire() {
        // The `task_notification` role is unknown to `Message`, so the
        // line falls through the untagged `Wire` variant onto the
        // typed notification.
        let json = serde_json::json!({
            "role": "task_notification",
            "label": "sleep 1",
            "kind": "agent",
            "outcome": {"status": "succeeded"},
            "body": "done",
        });
        let msg: AgentMessage = serde_json::from_value(json).unwrap();
        match msg.kind {
            AgentMessageKind::TaskNotification(n) => {
                assert_eq!(n.kind, TaskNotificationKind::Agent);
                assert_eq!(n.outcome, TaskOutcome::Succeeded);
            }
            other => panic!("expected TaskNotification, got {other:?}"),
        }
    }

    #[test]
    fn notification_presentation_is_selected_at_projection_time() {
        fn brief(notice: &TaskNotification) -> Cow<'_, str> {
            Cow::Borrowed(&notice.body[..4])
        }
        // Both the original row shape and a row carrying the retired cached
        // presentation retain the full source for the current policy to read.
        for obsolete in [false, true] {
            let mut row = serde_json::json!({"role":"task_notification", "label":"job", "kind":"bash",
                "outcome":{"status":"succeeded"}, "body":"full display text"});
            if obsolete {
                row["model_body"] = serde_json::json!("obsolete policy");
            }
            let message: AgentMessage = serde_json::from_value(row).unwrap();
            let stored = serde_json::to_value(&message).unwrap();
            assert!(stored.get("model_body").is_none());
            let presentations: [(NotificationPresenter, &str); 2] = [
                (brief, "full"),
                (TaskNotification::as_stored, "full display text"),
            ];
            for (present, expected) in presentations {
                let Some(Message::User(user)) = message.to_projected_wire(present) else {
                    panic!("user projection")
                };
                let UserContent::Text(text) = &user.content[0] else {
                    panic!("text projection")
                };
                assert_eq!(
                    text.text,
                    format!("<task-notification>\n{expected}\n</task-notification>")
                );
                assert_eq!(serde_json::to_value(&message).unwrap(), stored);
            }
        }
    }

    #[test]
    fn task_notification_projects_to_framed_user_message() {
        let msg = AgentMessage::task_notification(TaskNotification::new(
            "sleep 1".to_string(),
            TaskNotificationKind::Bash,
            TaskOutcome::Succeeded,
            "exit code 0".to_string(),
        ));
        // No stored wire message, but it projects onto a framed user
        // message.
        assert!(msg.as_stored_wire().is_none());
        match msg.to_projected_wire(TaskNotification::as_stored) {
            Some(Message::User(u)) => {
                let text = match &u.content[0] {
                    UserContent::Text(t) => &t.text,
                    other => panic!("expected text, got {other:?}"),
                };
                assert_eq!(
                    text,
                    "<task-notification>\nexit code 0\n</task-notification>"
                );
            }
            other => panic!("expected User projection, got {other:?}"),
        }
    }
}

/// Host-provided context projected to the provider as a user-role message.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct InternalContext {
    #[serde(rename = "role")]
    tag: ContextTag,
    pub text: String,
    /// Display-only text. Without a notice, context stays hidden in the transcript.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
enum ContextTag {
    #[serde(rename = "internal_context")]
    InternalContext,
}
