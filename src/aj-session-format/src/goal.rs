//! What a goal has used, as a rule over the entries of a session.
//!
//! Usage is stored with no goal. It is a sum over entries, and there are
//! two readers of that sum: a store that adds it up for a session it
//! opens, and a host that keeps it current as entries are committed. Both
//! apply the rule defined here, so they cannot come to differ.

use std::time::Duration;

use aj_agent::goal::{Goal, GoalStatus};
use serde::{Deserialize, Serialize};

/// A goal as an entry holds it: what it is and where it stands. What it
/// has used is in no record, because the entries stored while it was
/// active say that already (see [`GoalUsage`]).
///
/// A record older hosts wrote also holds `tokens_used` and
/// `time_used_seconds`, a counter they kept. It reads as one without.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalRecord {
    pub id: String,
    pub objective: String,
    pub status: GoalStatus,
    pub token_budget: Option<u64>,
}

impl GoalRecord {
    /// What a record holds of `goal`.
    pub fn of(goal: &Goal) -> Self {
        Self {
            id: goal.id.clone(),
            objective: goal.objective.clone(),
            status: goal.status,
            token_budget: goal.token_budget,
        }
    }

    /// The goal with what it has `used`, as a host shows it.
    pub fn with_usage(self, used: GoalUsage) -> Goal {
        Goal {
            id: self.id,
            objective: self.objective,
            status: self.status,
            token_budget: self.token_budget,
            tokens_used: used.tokens,
            time_used_seconds: used.time.as_secs(),
        }
    }
}

/// What a goal has used, as a sum over the entries stored while its last
/// record said active.
///
/// - `tokens`: what each response and compaction stored then spent (see
///   [`tokens_spent`]). One stored after the record that ended the stretch
///   does not count, even when its turn began before it.
/// - `time`: the time between the entries stored then, of every agent:
///   each entry adds the time since the one stored before it (see
///   [`WorkClock`]). Whatever an agent or its tools store is work, and
///   so is the wait for a background task, which ends in the task's
///   notification. Only the wait for the user is left out: the time
///   before a message of the user's or a record of the goal. A host that
///   was gone adds none either, because an open pauses the goal before
///   it stores anything else.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GoalUsage {
    pub tokens: u64,
    pub time: Duration,
}

/// What a response or a compaction spent of a goal's budget. Cache writes
/// are new input, cache reads are reused context.
pub fn tokens_spent(usage: &aj_models::types::Usage) -> u64 {
    usage
        .input
        .saturating_add(usage.cache_write)
        .saturating_add(usage.output)
}

/// What the time before an entry was, by the entry's row type
/// ([`crate::LogEntryKind::row_type`]).
enum Gap {
    /// Agents worked. This is what an entry says unless it is listed
    /// otherwise, so that a kind of entry added later loses no work.
    Worked,
    /// An agent waited for the user, who then did what the entry holds.
    Waited,
    /// The entry says nothing about it, and is no point in time to count
    /// from: the entry after it counts from the one before it.
    Passed,
}

impl Gap {
    fn before(row_type: &str) -> Self {
        match row_type {
            // A record of the goal is the user's doing while an agent
            // waits: a resume, an edit, a changed budget. One the model
            // asks for mid-turn loses the moment since the entry before.
            "user" | "goal_change" => Self::Waited,
            // A host stores the goal's context ahead of whatever starts a
            // turn, at the moment the turn starts, so what started it
            // says whether the time before counts.
            "internal_context" => Self::Passed,
            // The user changes a setting while agents work or while they
            // wait, and the entry does not say which.
            "system_prompt"
            | "context"
            | "model_change"
            | "oracle_model_change"
            | "oracle_thinking_change"
            | "oracle_speed_change"
            | "oracle_verbosity_change"
            | "account_change"
            | "thinking_change"
            | "speed_change"
            | "verbosity_change"
            | "env_change" => Self::Passed,
            _ => Self::Worked,
        }
    }
}

/// The time a goal's agents worked, counted one entry at a time.
///
/// Give it the entries stored while the goal was active, of every agent,
/// in the order they were stored, beginning with the record that said
/// active. `P` says when an entry was stored: a timestamp, or a position
/// whose timestamp is looked up later. Each entry returns the stretch of
/// time it adds to the goal's, if any. Stretches come in order and do not
/// overlap, and one that begins where the last ended continues it.
#[derive(Clone, Copy, Debug)]
pub struct WorkClock<P> {
    /// When the entry was stored that time counts from.
    from: Option<P>,
}

impl<P> Default for WorkClock<P> {
    fn default() -> Self {
        Self { from: None }
    }
}

impl<P: Copy> WorkClock<P> {
    /// Count the entry of `row_type` stored at `at`.
    pub fn entry(&mut self, row_type: &str, at: P) -> Option<(P, P)> {
        let gap = Gap::before(row_type);
        if matches!(gap, Gap::Passed) {
            return None;
        }
        let from = self.from.replace(at)?;
        matches!(gap, Gap::Worked).then_some((from, at))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LogEntry, LogEntryKind};

    /// A stored record keeps reading after its counter left the format.
    #[test]
    fn a_record_with_the_counter_older_hosts_kept_reads_without_it() {
        let line = r#"{"id":"00000002","parent_id":"00000001","timestamp":"2026-07-01T00:00:00Z","thread":"user","type":"goal_change","goal":{"id":"g","objective":"ship it","status":"active","token_budget":500,"tokens_used":123,"time_used_seconds":45}}"#;
        let entry = LogEntry::from_json(line).expect("an entry");
        let LogEntryKind::GoalChange { goal: Some(goal) } = &entry.entry else {
            panic!("a goal record, not {entry:?}");
        };
        let record = GoalRecord {
            id: "g".into(),
            objective: "ship it".into(),
            status: GoalStatus::Active,
            token_budget: Some(500),
        };
        assert_eq!(goal, &record);
        let stored = serde_json::to_value(&entry).expect("JSON");
        assert_eq!(
            stored["goal"],
            serde_json::json!({"id":"g","objective":"ship it","status":"active","token_budget":500})
        );
    }
}
