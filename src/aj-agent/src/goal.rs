//! Goal data and the application-owned capability exposed to tools.
//!
//! The runtime neither persists goals nor schedules their continuations.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalStatus {
    Active,
    Paused,
    Blocked,
    BudgetLimited,
    UsageLimited,
    Complete,
}

impl GoalStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Paused => "paused",
            Self::Blocked => "blocked",
            Self::BudgetLimited => "budget limited",
            Self::UsageLimited => "usage limited",
            Self::Complete => "complete",
        }
    }
}

/// A goal on the user branch with what it has used so far. Usage belongs
/// to this line of work, not to the session-wide spending ledger. It is not
/// stored with the goal: it is a sum over the entries stored while the goal
/// was active (see [`GoalUsage`]), which a host fills in here for whoever it
/// shows the goal to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Goal {
    pub id: String,
    pub objective: String,
    pub status: GoalStatus,
    pub token_budget: Option<u64>,
    pub tokens_used: u64,
    pub time_used_seconds: u64,
}

impl Goal {
    pub fn remaining_tokens(&self) -> Option<u64> {
        self.token_budget
            .map(|budget| budget.saturating_sub(self.tokens_used))
    }
}

/// What a goal has used, as a sum over the entries stored while its last
/// record said active.
///
/// - `tokens`: what each response and compaction stored then spent (see
///   [`tokens_spent`]). One stored after the record that ended the stretch
///   does not count, even when its turn began before it.
/// - `time`: what it took to produce each response, tool result,
///   compaction and task notification stored then, of every agent: the
///   time since the entry stored before it (see [`counts_time`]). A
///   notification's time is what its background task ran for while no
///   agent did anything else. The time before any other entry is left out:
///   an agent was waiting then, for the user's message or for a host to
///   come back.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GoalUsage {
    pub tokens: u64,
    pub time: std::time::Duration,
}

/// Whether the time before an entry of this type, as the store files it,
/// was spent working on a goal (see [`GoalUsage`]).
pub fn counts_time(entry_type: &str) -> bool {
    matches!(
        entry_type,
        "assistant" | "tool_result" | "tool_activity" | "compaction" | "task_notification"
    )
}

/// Whether an entry of this type is no point in time to count from, so
/// that the entry after it counts from the one before it. A host stores
/// the goal's context ahead of whatever starts a turn, at the moment the
/// turn starts: what started it says whether the time before it counts. A
/// record that repeats active is one older hosts wrote whenever usage
/// changed.
pub fn passes_time(entry_type: &str) -> bool {
    matches!(entry_type, "internal_context" | "goal_change")
}

/// What a response or a compaction spent of a goal's budget. Cache writes
/// are new input, cache reads are reused context.
pub fn tokens_spent(usage: &aj_models::types::Usage) -> u64 {
    usage
        .input
        .saturating_add(usage.cache_write)
        .saturating_add(usage.output)
}

/// User-facing operations. Model tools expose only Get, Create, Complete,
/// Block and Pause. Only the user can replace a goal, change its budget,
/// edit its objective or resume pursuit.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum GoalAction {
    Get,
    Create {
        objective: String,
        token_budget: Option<u64>,
    },
    Edit {
        objective: String,
    },
    SetBudget {
        token_budget: Option<u64>,
    },
    Replace {
        objective: String,
        token_budget: Option<u64>,
    },
    Pause,
    Resume,
    Clear,
    Complete,
    Block,
}

/// A user command, optionally addressed to the goal the user was viewing.
/// A mismatched identity refuses the whole command, including replacement.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoalRequest {
    pub action: GoalAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_goal_id: Option<String>,
}

impl GoalRequest {
    pub fn for_goal(goal_id: impl Into<String>, action: GoalAction) -> Self {
        Self {
            action,
            expected_goal_id: Some(goal_id.into()),
        }
    }
}

impl From<GoalAction> for GoalRequest {
    fn from(action: GoalAction) -> Self {
        Self {
            action,
            expected_goal_id: None,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum GoalError {
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    Conflict(String),
    #[error("goal pursuit requires an interactive session host and is unavailable to subagents")]
    Unsupported,
    #[error("goal operation failed: {0}")]
    Storage(String),
}

pub type GoalFuture = Pin<Box<dyn Future<Output = Result<Option<Goal>, GoalError>> + Send>>;
/// The turn token fences interruption. The revision identifies the goal context
/// sampled by the originating inference, so live edits cannot accept stale tools.
pub type GoalControl =
    Arc<dyn Fn(GoalAction, tokio_util::sync::CancellationToken, u64) -> GoalFuture + Send + Sync>;

/// Admit Main inference before provider work. The host returns the revision
/// of queued goal context.
/// Admission and user goal mutations must share the same serialization boundary.
pub type GoalAdmission = Arc<
    dyn Fn(
            tokio_util::sync::CancellationToken,
        ) -> Pin<Box<dyn Future<Output = Result<u64, GoalError>> + Send>>
        + Send
        + Sync,
>;
