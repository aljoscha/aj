//! Branch identity and creation. A thread names a Main thread, not a moving
//! transcript head. Selecting an address is a client operation.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::{PromptInput, ThreadChanges};

/// A Main thread within its session. Labels are never addresses.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThreadAddress {
    pub session: String,
    pub thread: i64,
}

/// A committed thread. Startup failure does not undo its first accepted
/// action, so the caller opens this address rather than repeating the fork.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadCreated {
    pub address: ThreadAddress,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incomplete: Option<String>,
}

/// A thread's directory row. Activity belongs to this thread, not siblings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadSummary {
    pub id: i64,
    pub parent: Option<(i64, u64)>,
    pub tag: Option<String>,
    #[serde(default)]
    pub archived: bool,
    #[serde(default)]
    pub live: bool,
    #[serde(default)]
    pub working: bool,
    pub last_seq: Option<u64>,
    pub last_activity: DateTime<Utc>,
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
