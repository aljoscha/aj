//! What a goal has used, as a rule over the entries of a session.
//!
//! Usage is stored with no goal. It is a sum over entries, and there are
//! two readers of that sum: a store that adds it up for a session it
//! opens, and a host that keeps it current as entries are committed. Both
//! apply the rule defined here, so they cannot come to differ.

use std::time::Duration;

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
