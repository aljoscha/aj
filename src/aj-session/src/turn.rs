//! The state of an agent's turn, as its thread stores it.
//!
//! The state changes in the transaction that appends an entry (see
//! [`after`]): the first entry of a turn stores it as working, the
//! assistant message that ends it stores it as idle, and the aborted
//! message of a cancelled turn stores it as stopped. A turn that ends
//! without such an entry has its end stored by its agent (see
//! [`aj_agent::store::SessionStore::turn_ended`]). A turn that appends
//! nothing stores nothing.
//!
//! A stopped agent waits for the user. What is accepted for it meanwhile
//! is stored and waits with it, and no turn starts for it by itself. The
//! first entry of the turn the user then starts stores it as working.
//!
//! A process that dies mid-turn leaves working behind, which is how a
//! later process knows the turn was cut short. A log that comes to be on
//! such a thread without running its turn reports it as
//! [`TurnState::Interrupted`] (see [`crate::SessionLog::set_head`] and
//! [`crate::SessionLog::pick_up_turn`]). That reading is not stored, so
//! it is made again by every open and every return to the branch until a
//! turn starts there. An interrupted agent waits for the user as a
//! stopped one does.
//!
//! The main agent's state belongs to the thread it is on. On a
//! draft it has none: the first entry of work creates the thread.
//!
//! A sub-agent's state belongs to its own thread, its run on the
//! selected branch, which its spawn
//! entry starts. The run that entry opens is a turn, so the thread
//! is stored as `working` with the entry.

use aj_agent::events::{AgentId, SubAgentConclusion};

use crate::SessionError;

/// The state of an agent's turn.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TurnState {
    #[default]
    Idle,
    Working,
    /// No turn runs and the agent waits for the user: its turn was
    /// cancelled, its run ended failed, or a compaction of its context
    /// failed.
    Stopped,
    /// The turn is stored as working and its process ended before it did.
    Interrupted,
}

impl TurnState {
    /// Whether the agent waits for the user, so that nothing starts a
    /// turn for it by itself.
    pub fn waits_for_user(self) -> bool {
        matches!(self, Self::Stopped | Self::Interrupted)
    }

    /// The stored state, the `turn` column of the thread. An interrupted
    /// turn is the working turn its process left behind.
    pub(crate) fn stored(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Working | Self::Interrupted => "working",
            Self::Stopped => "stopped",
        }
    }

    pub(crate) fn parse(turn: &str) -> Option<Self> {
        match turn {
            "idle" => Some(Self::Idle),
            "working" => Some(Self::Working),
            "stopped" => Some(Self::Stopped),
            _ => None,
        }
    }
}

/// The turn state an appended entry leaves its thread in, or `None`
/// for an entry that says nothing about a turn. The store applies this in
/// the transaction that appends the entry, so a turn costs no commit of
/// its own.
///
/// Input the model has to answer leaves the turn working: a user message,
/// a tool result, a task notification, host context, an assistant message
/// that calls tools, and the record that spawns a sub-agent's run. An
/// assistant message that completed and calls none ends the main agent's
/// turn. An aborted one is the last entry of a cancelled turn and leaves
/// its agent stopped. One that failed decides nothing: the attempt may
/// be retried or its context compacted, and a host that dies meanwhile
/// leaves a turn to continue.
///
/// A failed compaction ends the turns its driver runs for the main agent
/// and leaves it stopped: what waits for the agent would be taken into
/// the context that could not be compacted.
///
/// A sub-agent's run is working until its end record, whatever its last
/// completed message says: the run still owes its report, and a reader
/// that found the turn idle would take the run for finished. So a
/// completed assistant message does not end a sub-agent's turn. The end
/// record of its run does. A run that ended failed was cancelled, cut
/// short or broke, and told its parent so once. It leaves its agent
/// stopped.
///
/// A turn that ends any other way, a failure or a cancel while tools ran
/// for example, has its end stored by its agent (see
/// [`aj_agent::store::SessionStore::turn_ended`]).
pub(crate) fn after(entry: &crate::LogEntry) -> Option<TurnState> {
    use aj_models::types::{AssistantContent, Message, StopReason};
    let sub = entry.thread == crate::ThreadKind::Sub;
    match &entry.entry {
        crate::LogEntryKind::SubAgentSpawn { .. } => Some(TurnState::Working),
        crate::LogEntryKind::SubAgentEnd { conclusion, .. } => Some(match conclusion {
            SubAgentConclusion::Failed => TurnState::Stopped,
            SubAgentConclusion::Completed | SubAgentConclusion::Truncated => TurnState::Idle,
        }),
        crate::LogEntryKind::CompactionFailed { .. } => Some(TurnState::Stopped),
        crate::LogEntryKind::Message { message } => match message.as_stored_wire() {
            Some(Message::Assistant(assistant)) => {
                let calls =
                    |content: &AssistantContent| matches!(content, AssistantContent::ToolCall(_));
                if assistant.stop_reason == StopReason::Aborted {
                    Some(TurnState::Stopped)
                } else if !assistant.stop_reason.completed() {
                    None
                } else if assistant.content.iter().any(calls) {
                    Some(TurnState::Working)
                } else {
                    (!sub).then_some(TurnState::Idle)
                }
            }
            Some(Message::User(_) | Message::ToolResult(_)) => Some(TurnState::Working),
            // A task notification and host context reach the model as a
            // user message. Tool activity is an audit record and does not.
            None => message
                .to_projected_wire()
                .is_some()
                .then_some(TurnState::Working),
        },
        _ => None,
    }
}

impl crate::log::Held {
    /// The state of `agent`'s turn. A sub-agent's is that of its run on
    /// the selected branch as this process stored or picked it up, and
    /// idle before either.
    pub(crate) fn turn_of(&self, agent: AgentId) -> TurnState {
        match agent {
            AgentId::Main => self.turn,
            AgentId::Sub(n) => self.sub_turn(n),
        }
    }

    /// The sub-agents of the selected branch whose turn this process
    /// started and has not ended, in ascending order.
    pub(crate) fn working_subs(&self) -> Vec<usize> {
        self.subs_in(TurnState::Working)
    }

    /// The agents of the selected branch whose turn reads as
    /// interrupted: the main agent first, then sub-agents by number.
    pub(crate) fn interrupted(&self) -> Vec<AgentId> {
        let main = (self.turn == TurnState::Interrupted).then_some(AgentId::Main);
        let subs = self.subs_in(TurnState::Interrupted);
        main.into_iter()
            .chain(subs.into_iter().map(AgentId::Sub))
            .collect()
    }

    /// The sub-agents of the selected branch whose turn is in `state`,
    /// in ascending order.
    fn subs_in(&self, state: TurnState) -> Vec<usize> {
        let mut found: Vec<usize> = self
            .sub_runs
            .keys()
            .copied()
            .filter(|n| self.sub_turn(*n) == state)
            .collect();
        found.sort_unstable();
        found
    }
}

impl crate::log::StoreHandle {
    /// Store `turn` for `agent`. An append stores the state its entry
    /// leaves (see [`after`]), so this is for a turn that ends without an
    /// entry that says so. A refused save leaves the state as it was, and
    /// the caller does not go on. One the database was too
    /// busy to take reports [`SessionError::is_busy`].
    ///
    /// The write is skipped only when this writer knows the store holds
    /// `turn` already: it stored or read that state itself. A sub-agent's
    /// state it has not read is unknown, not idle, so it is written.
    ///
    /// An agent without a thread has stored nothing, so it holds no turn
    /// to end and nothing to wait with. Storing it as working is an
    /// error.
    pub(crate) fn set_turn(&self, agent: AgentId, turn: TurnState) -> Result<(), SessionError> {
        // The connection's lock, which the caller holds, keeps another
        // write from coming between the read of what is held and the
        // change of it. What is held is locked for each of the two only,
        // not across the write.
        self.ensure_writable()?;
        let id = &self.session_id;
        match agent {
            AgentId::Main => {
                let (known, main) = {
                    let held = self.held();
                    (held.turn, held.main)
                };
                // The main agent's state is read whenever the log comes to
                // be on a thread, so this is what the store holds.
                let Some(thread_id) = main else {
                    if turn != TurnState::Working {
                        return Ok(());
                    }
                    let agent = "the main agent".to_owned();
                    return Err(crate::sqlite::SqliteError::NoThread(agent).into());
                };
                if known.stored() != turn.stored() {
                    self.writable()?.set_turn(id, thread_id, turn)?;
                }
                self.held().turn = turn;
            }
            AgentId::Sub(n) => {
                let (run, known) = {
                    let held = self.held();
                    let run = held.sub_runs.get(&n).copied();
                    let known = run.and_then(|run| held.sub_turns.get(&run).copied());
                    (run, known)
                };
                let Some(thread_id) = run else {
                    if turn != TurnState::Working {
                        // No run on this branch, so no turn to end.
                        return Ok(());
                    }
                    return Err(crate::sqlite::SqliteError::Invalid(format!(
                        "sub-agent {n} has no run on this branch to hold a turn"
                    ))
                    .into());
                };
                if known.is_none_or(|known| known.stored() != turn.stored()) {
                    self.writable()?.set_turn(id, thread_id, turn)?;
                }
                self.held().sub_turns.insert(thread_id, turn);
            }
        }
        Ok(())
    }
}
