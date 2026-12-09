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
/// - `time`: what it took to produce each response, tool result,
///   compaction and task notification stored then, of every agent: the
///   time since the entry stored before it (see [`WorkClock`]). A
///   notification's time is what its background task ran for while no
///   agent did anything else. The time before any other entry is left out:
///   an agent was waiting then, for the user's message or for a host to
///   come back.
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
    /// Agents worked, and the entry is what they produced.
    Worked,
    /// An agent waited for what the entry brought.
    Waited,
    /// The entry says nothing about it, and is no point in time to count
    /// from: the entry after it counts from the one before it. A host
    /// stores the goal's context ahead of whatever starts a turn, at the
    /// moment the turn starts, so what started it says whether the time
    /// before counts. A record that repeats active is one older hosts
    /// wrote whenever usage changed.
    Passed,
}

impl Gap {
    fn before(row_type: &str) -> Self {
        match row_type {
            "assistant" | "tool_result" | "tool_activity" | "compaction" | "task_notification" => {
                Self::Worked
            }
            "internal_context" | "goal_change" => Self::Passed,
            _ => Self::Waited,
        }
    }
}

/// The time a goal's agents worked, counted one entry at a time.
///
/// Give it the entries stored while the goal was active, of every agent,
/// in the order they were stored. `P` says when an entry was stored: a
/// timestamp, or a position whose timestamp is looked up later. Each
/// entry returns the stretch of time it adds to the goal's, if any.
/// Stretches come in order and do not overlap, and one that begins where
/// the last ended continues it.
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
    /// A clock for the stretch a record began that said active, stored
    /// at `at`. `None` for a record that does not say when.
    pub fn starting_at(at: Option<P>) -> Self {
        Self { from: at }
    }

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
