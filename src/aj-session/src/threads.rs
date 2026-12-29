//! A session's threads: what a writer and a reader know of the threads
//! the store holds.
//!
//! A thread is one line of a session's entries: the main thread, a
//! branch of it, or a sub-agent's run. A thread that does not start the
//! session points at the entry it continues from, in another thread, and
//! holds none of that thread's entries itself. Reading a branch is reading its thread, then its
//! parent thread up to the fork point, and so on to the root.
//!
//! The session's meta entries (the system prompt, what it was assembled
//! from) are filed in the root thread, which the system prompt starts. They
//! belong to every branch, wherever it leaves the root thread.
//!
//! The log's writer names the thread each entry goes to and the store
//! answers its position. [`Threads`] holds each thread's fork point and
//! last entry: [`Threads::start`] adds one the writer created and
//! [`Threads::extend`] moves its end to an entry.
//!
//! A thread is created for its first input and may hold no entry
//! yet. Its thread is empty: it ends at the entry it continues from, and
//! no reader takes that entry for one of its own.
//!
//! A read of the branch a draft is on files the draft's entries in one
//! more thread, which the store does not have (see
//! [`crate::log::LogSnapshot`]).

use std::collections::HashMap;

use aj_agent::events::AgentId;

use crate::log::{EntryId, LogEntry, ThreadKind};
use crate::sqlite::{SqliteError, ThreadId, ThreadRow};

/// Whose entries a stored entry's thread carries. A meta entry is the
/// session's and is filed with the main agent's first thread, which it may
/// start. A sub-agent entry without its number is refused before it is
/// filed.
pub(crate) fn owner_of(entry: &LogEntry) -> AgentId {
    entry.agent().unwrap_or(AgentId::Main)
}

/// Whether an entry of `kind` filed at position `seq` becomes its
/// thread's last entry. A meta entry is filed beside the entries of the
/// session's first thread and does not, so the entry before it can still
/// be continued. The session's first entry starts that thread, whatever
/// its kind: the system prompt is its last entry until one follows it.
pub(crate) fn ends_thread(kind: ThreadKind, seq: u64) -> bool {
    kind != ThreadKind::Meta || seq == 1
}

/// What a reader choosing entries needs to know of one, without its body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Class {
    /// A message that is not a tool's output. A page of history starts at
    /// one of these.
    Message,
    /// A tool result or nested tool activity.
    ToolOutput,
    /// A state entry: settings, a compaction, a sub-agent's spawn, the
    /// system prompt.
    State,
}

impl Class {
    /// The class of a stored row type (see
    /// [`LogEntryKind::message_type`]).
    pub(crate) fn of_type(kind: &str) -> Self {
        if TOOL_OUTPUT_TYPES.contains(&kind) {
            Self::ToolOutput
        } else if MESSAGE_TYPES.contains(&kind) {
            Self::Message
        } else {
            Self::State
        }
    }
}

/// The row types of [`Class::Message`].
pub(crate) const MESSAGE_TYPES: &[&str] =
    &["user", "assistant", "task_notification", "internal_context"];

/// The row types of [`Class::ToolOutput`].
pub(crate) const TOOL_OUTPUT_TYPES: &[&str] = &["tool_result", "tool_activity"];

/// The row types of [`Class::State`]: the serialized name of every
/// [`LogEntryKind`] but `Message`. The store selects state entries
/// by this list and refuses to file one it does not name, so a new kind is
/// added here with its variant. The order is that of the `entries_state`
/// index, which serves a query only while the two lists are the same.
pub(crate) const STATE_TYPES: &[&str] = &[
    "system_prompt",
    "context",
    "model_change",
    "oracle_model_change",
    "oracle_thinking_change",
    "oracle_speed_change",
    "oracle_verbosity_change",
    "account_change",
    "thinking_change",
    "speed_change",
    "verbosity_change",
    "env_change",
    "goal_change",
    "code_mode_store",
    "sub_agent_spawn",
    "sub_agent_end",
    "compaction_failed",
    "compaction",
];

/// One line of a session's entries.
#[derive(Clone, Debug)]
pub(crate) struct Thread {
    pub owner: AgentId,
    /// A deleted continuation retained only as ancestry.
    history_only: bool,
    /// The entry this thread continues from: its thread and position.
    pub parent: Option<(usize, u64)>,
    /// Position and id of the thread's last entry, not counting
    /// the meta entries filed beside it. An empty thread names the entry
    /// it continues from here, and the session's first names none, at
    /// position `0`.
    pub tip: u64,
    /// A run only exists in a fork if its first entry was already committed.
    pub first: Option<u64>,
    pub tip_id: EntryId,
    /// The id the store keeps this thread under, `None` for the
    /// thread a read files a draft's entries in.
    pub id: Option<ThreadId>,
}

impl Thread {
    pub(crate) fn is_branch(&self) -> bool {
        self.owner == AgentId::Main && !self.history_only
    }

    /// Whether the thread holds no entry of its own: it was created and
    /// no entry has landed in it.
    pub(crate) fn is_empty(&self) -> bool {
        self.tip == self.parent.map_or(0, |(_, at)| at)
    }

    /// Whether a main thread holds an entry of the main agent. The root
    /// thread that ends at the session's first entry does only when that
    /// entry is the main agent's (`first_is_main`), not the system prompt.
    fn holds_main_entry(&self, first_is_main: bool) -> bool {
        !self.is_empty() && (self.tip != 1 || first_is_main)
    }
}

/// A session's threads, in the order they started. A thread is known here
/// by its place in that order.
#[derive(Clone, Debug, Default)]
pub(crate) struct Threads {
    threads: Vec<Thread>,
    /// Each stored thread's place in `threads`, by its id.
    stored: HashMap<ThreadId, usize>,
}

impl Threads {
    /// The threads the store holds for a session, which arrive in the
    /// order they started.
    pub(crate) fn stored(
        rows: Vec<ThreadRow>,
        timeline: &crate::sqlite::Timeline,
    ) -> Result<Self, SqliteError> {
        let mut threads = Self::default();
        for row in rows {
            let parent = match row.parent {
                Some((thread_id, at)) => {
                    let thread = threads.thread_of(thread_id).ok_or_else(|| {
                        SqliteError::Invalid(format!(
                            "thread {} continues from one that starts after it",
                            row.id
                        ))
                    })?;
                    Some((thread, at))
                }
                None => None,
            };
            let index = threads.threads.len();
            threads.stored.insert(row.id, index);
            threads.threads.push(Thread {
                owner: row.owner,
                history_only: row.history_only,
                parent,
                tip: row.last_seq,
                first: timeline.first_run_entry(row.id),
                tip_id: row.last_entry_id,
                id: Some(row.id),
            });
        }
        Ok(threads)
    }

    /// Add a thread of `owner` that holds no entry yet. `parent` is the
    /// entry it continues from, by thread and position, and `parent_id`
    /// that entry's id. `id` is what the store created it as, `None` for
    /// a draft's thread. Returns the thread.
    pub(crate) fn start(
        &mut self,
        owner: AgentId,
        id: Option<ThreadId>,
        parent: Option<(usize, u64)>,
        parent_id: EntryId,
    ) -> usize {
        let index = self.threads.len();
        if let Some(id) = id {
            self.stored.insert(id, index);
        }
        self.threads.push(Thread {
            owner,
            history_only: false,
            parent,
            tip: parent.map_or(0, |(_, at)| at),
            first: None,
            tip_id: parent_id,
            id,
        });
        index
    }

    /// Note that `entry` is at position `seq` of `thread`: the thread ends
    /// there, unless the entry is filed beside it (see [`ends_thread`]).
    pub(crate) fn land(&mut self, thread: usize, entry: &LogEntry, seq: u64) {
        if ends_thread(entry.thread, seq) {
            self.extend(thread, seq, &entry.id);
        }
    }

    /// Move the end of `thread` to the entry `id` at position `seq`.
    pub(crate) fn extend(&mut self, thread: usize, seq: u64, id: &EntryId) {
        let thread = &mut self.threads[thread];
        thread.first.get_or_insert(seq);
        thread.tip = seq;
        thread.tip_id = id.clone();
    }

    /// The place of the thread stored as `thread_id`, `None` for one that
    /// started
    /// after these threads were read.
    pub(crate) fn thread_of(&self, thread_id: ThreadId) -> Option<usize> {
        self.stored.get(&thread_id).copied()
    }

    /// Only surviving Main threads can be selected. Ancestry lookups
    /// use `thread_of` instead so they still find shared prefixes.
    pub(crate) fn branch(&self, id: ThreadId) -> Option<usize> {
        self.thread_of(id).filter(|&i| self.threads[i].is_branch())
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &Thread> {
        self.threads.iter()
    }

    pub(crate) fn get(&self, thread: usize) -> Option<&Thread> {
        self.threads.get(thread)
    }

    /// Where the entry `id` sits if it is the last entry of a thread. An
    /// empty thread has no entry, so the one it continues from is not its.
    pub(crate) fn tip(&self, id: &EntryId) -> Option<(usize, u64)> {
        let mut threads = self.threads.iter().enumerate();
        threads.find_map(|(index, thread)| {
            (thread.tip_id == *id && !thread.is_empty()).then_some((index, thread.tip))
        })
    }

    /// The main agent's thread that was last appended to, `None` when
    /// none holds an entry of the main agent. A thread that holds no
    /// entry is not it. The root thread ends at the session's first
    /// entry until one follows it, and counts then only when that entry
    /// is the main agent's (`first_is_main`), not the system prompt.
    pub(crate) fn last_main(&self, first_is_main: bool) -> Option<usize> {
        let tips = self
            .threads
            .iter()
            .enumerate()
            .filter(|(_, thread)| thread.is_branch() && thread.holds_main_entry(first_is_main));
        let (last, _) = tips.max_by_key(|(_, thread)| thread.tip)?;
        Some(last)
    }

    /// The thread of every sub-agent's run on `path`, by sub-agent
    /// number: the run the branch shows. Another branch may hold a run of
    /// the same number, which is not it.
    ///
    /// This is a history lookup. Execution, pending work and task recovery
    /// use [`Self::owned_runs`] instead.
    pub(crate) fn runs(&self, path: &Path) -> HashMap<usize, usize> {
        let mut runs: HashMap<usize, usize> = HashMap::new();
        // In the order the threads started, so of two runs of one number
        // on a branch the later one is kept.
        for (index, thread) in self.threads.iter().enumerate() {
            if let AgentId::Sub(agent) = thread.owner
                && path.tip(index, thread).is_some()
            {
                runs.insert(agent, index);
            }
        }
        runs
    }

    /// Runs created by this Main thread. History ancestry does not grant
    /// ownership: a fork can display a run without being allowed to drive it.
    pub(crate) fn owned_runs(&self, main: Option<usize>) -> HashMap<usize, usize> {
        let Some(main) = main else {
            return HashMap::new();
        };
        let mut runs = HashMap::new();
        for (index, thread) in self.threads.iter().enumerate() {
            if let AgentId::Sub(agent) = thread.owner
                && thread.parent.is_some_and(|(parent, _)| parent == main)
            {
                runs.insert(agent, index);
            }
        }
        runs
    }

    /// The thread of sub-agent `agent`'s run on the branch ending at
    /// `head` (see [`Self::runs`]).
    pub(crate) fn run_of(&self, head: Option<(usize, u64)>, agent: usize) -> Option<usize> {
        self.runs(&self.path(head)).remove(&agent)
    }

    /// The last entry of `agent`'s thread, `None` where it has none. For
    /// the main agent that is the most recently appended main entry of
    /// the session, on any branch (see [`Self::last_main`]). For a
    /// sub-agent it is the last entry of its run on the branch ending at
    /// `head`.
    pub(crate) fn leaf(
        &self,
        agent: AgentId,
        head: Option<(usize, u64)>,
        first_is_main: bool,
    ) -> Option<&EntryId> {
        let thread = match agent {
            AgentId::Main => self.last_main(first_is_main)?,
            AgentId::Sub(n) => self.run_of(head, n)?,
        };
        Some(&self.threads[thread].tip_id)
    }

    /// The threads a branch ending at `head` runs through, from its own up
    /// to the root, each with its last position on the branch.
    pub(crate) fn ancestry(&self, head: Option<(usize, u64)>) -> Vec<(usize, u64)> {
        let mut chain = Vec::new();
        let mut cursor = head;
        while let Some((thread, upto)) = cursor {
            chain.push((thread, upto));
            cursor = self.threads[thread].parent;
        }
        chain
    }

    /// What a view of the branch ending at `head` shows: that entry's
    /// thread up to it, each thread it continues from up to the fork point,
    /// and the sub-agent runs that start on those. Sibling branches and
    /// their sub-agents are not in it. Without a head it holds nothing.
    ///
    /// A view also shows every meta entry. Those filed after the point
    /// where the branch leaves the root thread are not on the path, so a
    /// reader with the entry in hand asks its kind as well.
    pub(crate) fn path(&self, head: Option<(usize, u64)>) -> Path {
        // The last position of each thread that is on the path, zero for
        // a thread that is not.
        let mut bounds = vec![0; self.threads.len()];
        for (thread, upto) in self.ancestry(head) {
            bounds[thread] = bounds[thread].max(upto);
        }
        // A thread is created after the one it continues from, so one pass
        // in creation order sees each sub-agent run's anchor first. Only
        // sub-agent runs join this way: a sibling branch also starts on
        // the path, and following it would leak that branch in.
        for (index, thread) in self.threads.iter().enumerate() {
            if let (AgentId::Sub(_), Some((parent, at))) = (thread.owner, thread.parent)
                && bounds[parent] >= at
                && bounds[index] == 0
            {
                // Only the selected user thread can keep advancing its
                // children. An ancestor contributes a fixed prefix, including
                // for a run that began before the cut and finished after it.
                bounds[index] = if Some(parent) == head.map(|(i, _)| i) {
                    u64::MAX
                } else {
                    bounds[parent]
                };
            }
        }
        Path { bounds }
    }
}

/// The entries one branch shows (see [`Threads::path`]).
#[derive(Clone, Debug)]
pub(crate) struct Path {
    bounds: Vec<u64>,
}

impl Path {
    /// Last position up to which this run can contribute entries.
    pub(crate) fn tip(&self, index: usize, run: &Thread) -> Option<u64> {
        let end = run.tip.min(self.bounds[index]);
        (run.first? <= end).then_some(end)
    }

    /// Whether the entry of `thread` at position `seq` is on the
    /// path. A thread that started after the path was taken is not.
    pub(crate) fn holds(&self, thread: usize, seq: u64) -> bool {
        self.bounds.get(thread).is_some_and(|bound| *bound >= seq)
    }
}

/// Finds where a page of one agent's history starts, from the entries
/// before the page's end, visited last to first: the nearest message of that
/// agent with at least `limit` entries between it and the end.
///
/// The main agent's pages count what a view of the branch shows: its own
/// entries and every sub-agent's. A sub-agent's pages count only its own
/// entries, which may be far apart. The path holds only the run of a
/// sub-agent number that the branch shows. Another branch may reuse it.
pub(crate) struct PageStart<'a> {
    threads: &'a Threads,
    path: &'a Path,
    owner: AgentId,
    limit: u64,
    counted: u64,
}

impl<'a> PageStart<'a> {
    pub(crate) fn new(threads: &'a Threads, path: &'a Path, owner: AgentId, limit: u64) -> Self {
        Self {
            threads,
            path,
            owner,
            limit: limit.max(1),
            counted: 0,
        }
    }

    /// Whether the page starts at this entry.
    pub(crate) fn visit(&mut self, seq: u64, thread: usize, class: Class) -> bool {
        if !self.path.holds(thread, seq) {
            return false;
        }
        let owner = self.threads.get(thread).map(|thread| thread.owner);
        if self.owner != AgentId::Main && owner != Some(self.owner) {
            return false;
        }
        self.counted += 1;
        self.counted >= self.limit && owner == Some(self.owner) && class == Class::Message
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// File entries in append order, each given as the thread it goes
    /// to. A thread is `(owner, the position it continues from)`, in the
    /// order they start. Returns the threads and the thread of the entry
    /// at each position.
    fn filed(
        threads: &[(AgentId, Option<u64>)],
        entries: &[usize],
    ) -> (Threads, std::collections::BTreeMap<u64, usize>) {
        let mut all = Threads::default();
        let mut filed: std::collections::BTreeMap<u64, usize> = Default::default();
        for (seq, thread) in (1..).zip(entries.iter().copied()) {
            if thread == all.iter().count() {
                let (owner, from) = threads[thread];
                let parent = from.map(|at| (filed[&at], at));
                let parent_id = from.map(|at| at.to_string()).unwrap_or_default();
                all.start(owner, None, parent, parent_id);
            }
            all.extend(thread, seq, &seq.to_string());
            filed.insert(seq, thread);
        }
        (all, filed)
    }

    #[test]
    fn a_path_holds_its_branch_and_the_runs_that_start_on_it_only() {
        // Positions:   1 root, 2 u1, 3 a1, 4 sub 1 (off a1), 5 u2,
        //              6 sub 1 again, 7 b1 (branch off u1),
        //              8 another sub 1 (off b1).
        let (threads, filed) = filed(
            &[
                (AgentId::Main, None),
                (AgentId::Sub(1), Some(3)),
                (AgentId::Main, Some(2)),
                (AgentId::Sub(1), Some(7)),
            ],
            &[0, 0, 0, 1, 0, 1, 2, 3],
        );
        let shown = |head: u64| -> Vec<u64> {
            let path = threads.path(Some((filed[&head], head)));
            let seqs = filed
                .iter()
                .filter(|(seq, thread)| path.holds(**thread, **seq));
            seqs.map(|(seq, _)| *seq).collect()
        };
        // The first branch shows its own sub-agent 1 and not the other's.
        assert_eq!(shown(5), [1, 2, 3, 4, 5, 6]);
        // The second starts at u1, so nothing after it on the first shows.
        assert_eq!(shown(7), [1, 2, 7, 8]);
        // A head in the middle of a thread cuts the thread there, and a
        // run that starts later is not on the path yet.
        assert_eq!(shown(2), [1, 2]);
        let nothing = threads.path(None);
        assert!(
            filed
                .iter()
                .all(|(seq, thread)| !nothing.holds(*thread, *seq))
        );
    }
}
