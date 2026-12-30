//! User thread identity and creation. A thread ID names a conversation, not a moving
//! transcript head. Selecting an address is a client operation.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::{PromptInput, ThreadChanges, ThreadId};

/// A user thread within its session. Labels are never addresses.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThreadAddress {
    pub session: String,
    pub thread: ThreadId,
}

/// A committed thread. Startup failure does not undo its first accepted
/// action, so the caller opens this address rather than repeating the fork.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadCreated {
    pub address: ThreadAddress,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incomplete: Option<String>,
}

/// Main's latest result in this runtime. The finish time distinguishes
/// consecutive results even when a directory update skips the whole turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FinishedTurn {
    pub outcome: crate::TurnOutcome,
    pub finished_at: DateTime<Utc>,
}

/// A thread's directory row. Activity belongs to this thread, not siblings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadSummary {
    /// Actual execution directory while the runtime is live.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_directory: Option<std::path::PathBuf>,
    pub id: ThreadId,
    pub parent: Option<(ThreadId, u64)>,
    pub tag: Option<String>,
    #[serde(default)]
    pub archived: bool,
    #[serde(default)]
    pub live: bool,
    #[serde(default)]
    pub working: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_turn: Option<FinishedTurn>,
    /// A turn was cut short and waits for the user to restart it.
    #[serde(default)]
    pub interrupted: bool,
    pub last_seq: Option<u64>,
    pub last_activity: DateTime<Utc>,
}

/// A one-off switcher read. The directory includes all projects for
/// unambiguous labels. Only the startup project and attached sessions
/// contribute prompt text. A gateway names each failed host once.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadListing {
    pub directory: crate::SessionList,
    pub previews: Vec<ThreadPreview>,
    pub incomplete: Vec<crate::HostFailure>,
}

/// Durable facts for one selectable thread, excluding inherited history.
/// Never sent on the live list stream.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadPreview {
    pub session_id: String,
    pub thread: ThreadId,
    pub created_at: DateTime<Utc>,
    pub prompt_count: usize,
    /// Full text for search. Fall back to the first nonempty goal objective.
    pub first_prompt: Option<String>,
    /// Last parent conversation message through the fork point, for navigation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork_message: Option<String>,
}

/// The committed entry a new thread continues from. `Before` replaces the
/// named message rather than continuing after it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ForkPoint {
    Entry(String),
    Before(String),
}

/// The first durable action creates the thread with that action. Merely
/// preparing a fork creates nothing on the host.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ForkStart {
    Prompt {
        input: PromptInput,
    },
    Goal {
        objective: String,
        token_budget: Option<u64>,
    },
}

/// Forking never changes the source runtime or any client's selection.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForkRequest {
    pub at: ForkPoint,
    #[serde(default, skip_serializing_if = "ThreadChanges::is_empty")]
    pub changes: ThreadChanges,
    pub start: ForkStart,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thread_interruption_defaults_for_older_hosts_and_round_trips() {
        let value = serde_json::json!({
            "id": ThreadId::from_u128(3), "parent": null, "tag": null,
            "last_seq": null, "last_activity": "2026-01-01T00:00:00Z"
        });
        let mut thread: ThreadSummary = serde_json::from_value(value).unwrap();
        assert!(!thread.interrupted);
        thread.interrupted = true;
        assert_eq!(
            serde_json::from_value::<ThreadSummary>(serde_json::to_value(&thread).unwrap())
                .unwrap(),
            thread
        );
    }

    #[test]
    fn fork_requires_an_explicit_first_action() {
        assert!(
            serde_json::from_value::<ForkRequest>(serde_json::json!({
                "at": {"entry": "anchor"}
            }))
            .is_err()
        );
        let request: ForkRequest = serde_json::from_value(serde_json::json!({
            "at": {"before": "message"},
            "start": {"kind": "prompt", "input": {"text": "hello"}}
        }))
        .unwrap();
        assert_eq!(request.at, ForkPoint::Before("message".into()));
        assert!(matches!(request.start, ForkStart::Prompt { .. }));
        assert!(
            crate::decode_request::<ForkRequest>(
                br#"{"at":{"entry":"anchor"},"start":{"kind":"name","tag":"draft"}}"#
            )
            .is_err()
        );
        assert!(request.changes.is_empty());
    }

    #[test]
    fn fork_requests_do_not_accept_a_draft_name() {
        let body = br#"{"at":{"entry":"anchor"},"tag":"draft","start":{"kind":"prompt","input":{"text":"hello"}}}"#;
        assert!(crate::decode_request::<ForkRequest>(body).is_err());
    }

    #[test]
    fn fork_commands_reject_unknown_nested_prompt_fields() {
        let body = serde_json::json!({
            "at": {"entry": "anchor"},
            "start": {"kind": "prompt", "input": {"text": "hello", "extra": true}}
        });
        assert!(crate::decode_request::<ForkRequest>(&serde_json::to_vec(&body).unwrap()).is_err());
    }
}
