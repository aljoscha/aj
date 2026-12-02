//! The per-session driver: one task per live session, owning what the
//! interactive drive loop owns today.
//!
//! It is the session's single writer. The turn set and the published
//! status are plain fields here rather than shared state, and every mutation arrives as a [`Request`], so a command can
//! never race a turn's own bookkeeping. Reads that need none of that (an
//! attach, a session list) go straight to [`LiveSession::status`] instead
//! of round-tripping through this task, which matters because the task can
//! be busy for the length of a head switch.
//!
//! It is also the session's single publisher. Frames leave here in one
//! order, which is what makes "live `entries` frames reach a stream in
//! strictly increasing seq order" true by construction. Every append to a
//! hosted log goes through the session's journal, which sends what the
//! append publishes under the lock that appended. This task learns of an
//! entry only from that stream, in [`Driver::on_committed`], so it
//! publishes positions in the order they were committed. A write this task
//! makes itself (a settings change, a goal record) takes the same path.
//!
//! **Request ordering.** Requests are answered one at a time in arrival
//! order: the loop awaits a command's completion before taking the next.
//! A caller that got its acceptance therefore knows every command accepted
//! before it has already taken effect, which is what lets a client sequence
//! gestures (a settings change and then the prompt that should run under it)
//! without a barrier of its own. The cost is that a slow command (a head
//! switch) delays every other client's, which is why refusals are cheap and
//! independent reads bypass this task entirely.

use std::collections::HashMap;
use std::sync::Arc;

use aj_agent::TurnError;
use aj_agent::events::{AgentEvent, AgentId};
use aj_agent::queue::QueueEdit;
use aj_agent::tool::{TaskId, TaskStatus};
use aj_models::types::UserContent;
use aj_session::{Committed, LogEntryKind, PersistenceFailure, TurnState, turn_unanswered};
use aj_wire::Frame;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::oneshot;

use crate::host::live::{self, LiveSession, ReleaseOutcome, ReleasedRow, Request, settings_of};
use crate::host::{
    Command, CommandOutcome, HeadTarget, HostError, HostShared, PERSISTENCE_FAILED_CODE, QueueOp,
    SettingsAxis, SettingsChange, mint_epoch, persistence_failure_message,
};
use crate::settings::{ConfirmOutcome, PersistAction};
use crate::turn::{Joined, TurnStart, Turns, running_work_counts};

mod goal;

#[cfg(test)]
mod compaction_tests;

/// Resolve a head target against `log` to the entry the head moves to.
///
/// A `before` target answers its entry's parent, which is what makes a branch
/// replace the message it was taken from rather than continue after it. An
/// entry the session does not have is a 404, and one with no parent is refused:
/// branching before a root would leave the session with no history at all,
/// and no transcript gesture can legitimately ask for it.
pub(super) fn resolve_head_target(
    log: &aj_session::SessionLog,
    target: &HeadTarget,
) -> Result<String, HostError> {
    let known = |id: &String| Ok::<_, HostError>(log.find(id).map_err(internal)?.is_some());
    let entry = match target {
        HeadTarget::Entry(entry) => Ok(entry.clone()),
        // Each lookup is a point read of the store.
        HeadTarget::Before(entry) => match log.find(entry).map_err(internal)? {
            Some(found) => match found.parent_id {
                Some(parent) if known(&parent)? => Ok(parent),
                // The client named a real entry, so a parent id the session does
                // not hold is a torn log rather than a bad request.
                Some(parent) => Err(HostError::Internal(
                    format!("entry {entry} names parent {parent}, which the log does not hold")
                        .into(),
                )),
                None => Err(HostError::Invalid(format!(
                    "entry {entry} starts the session, so there is nothing before it"
                ))),
            },
            None => Err(HostError::UnknownEntry(entry.clone())),
        },
    }?;
    let named = known(&entry)?;
    log.validate_head(&entry).map_err(|err| match err {
        aj_session::SessionError::InvalidHead(_) if named => {
            // A before request names the child, not the rejected parent.
            HostError::Invalid(match target {
                HeadTarget::Entry(entry) => {
                    format!("entry {entry} is not on the main thread and cannot be a head")
                }
                HeadTarget::Before(entry) => format!(
                    "cannot branch before entry {entry}: its parent is not on the main thread"
                ),
            })
        }
        aj_session::SessionError::InvalidHead(_) => {
            HostError::UnknownEntry(target.named().to_string())
        }
        other => internal(other),
    })?;
    Ok(entry)
}

pub(crate) struct Driver {
    session: Arc<LiveSession>,
    shared: Arc<HostShared>,
    turns: Turns,
    events: UnboundedReceiver<Committed>,
    requests: UnboundedReceiver<Request>,
    /// Fired once by the session log when a write fails and fuses it
    /// (see `SessionLog::install_failure_signal`). The log reports from
    /// the fuse itself, so a failure inside a detached task's append reaches
    /// this task the same way a foreground turn's does.
    persistence_failure: oneshot::Receiver<PersistenceFailure>,
    /// Set once the failure above has been consumed, so the receiver is never
    /// polled again and a turn that failed on that same write does not report
    /// the storage error a second time.
    persistence_failed: bool,
    /// The agents whose turn the user cancelled and that has not ended
    /// yet, each with whether the user queued input for it since. That
    /// input is the user acting after the cancel, so the turn's end is
    /// followed by a wake although it leaves the agent stopped. Input
    /// queued before the cancel waits with the agent. The store cannot
    /// tell the two apart: it learns of the cancel when the turn ends.
    cancelling: HashMap<AgentId, bool>,
    /// Explicit yield. Only synthetic goal continuation is held: queued input
    /// and task notifications retain their ordinary wake paths.
    waiting_for_input: bool,
    /// User goal input not yet admitted by Main. A yield decided against
    /// the earlier objective must not swallow that request to continue.
    goal_resume_pending: bool,
    /// A task ended since the runs that lost their owner were last looked
    /// for (see [`Self::end_unended_turns`]). An event is folded where
    /// nothing can be awaited, so the driver loop does the looking.
    task_ended: bool,
    goal: goal::GoalRun,
    /// Set once this materialization was ended from inside a request (see
    /// [`Self::stop_with`]). The driver loop returns when it sees it.
    stopped: bool,
    /// Zero means no goal history. User mutations advance this revision, which
    /// admission returns to fence tools from an older objective or stop request.
    goal_revision: u64,
}

impl Driver {
    pub(crate) fn new(
        session: Arc<LiveSession>,
        shared: Arc<HostShared>,
        events: UnboundedReceiver<Committed>,
        requests: UnboundedReceiver<Request>,
        persistence_failure: oneshot::Receiver<PersistenceFailure>,
        goal_revision: u64,
    ) -> Self {
        let turns = Turns::new();
        let goal = goal::GoalRun::new(session.status().goal.clone());
        Self {
            session,
            shared,
            turns,
            events,
            requests,
            persistence_failure,
            persistence_failed: false,
            cancelling: HashMap::new(),
            waiting_for_input: false,
            goal_resume_pending: false,
            task_ended: false,
            goal,
            stopped: false,
            goal_revision,
        }
    }

    pub(crate) async fn run(mut self) {
        loop {
            tokio::select! {
                biased;

                // A fused log first: nothing this task could do for a request
                // is safe once the log refuses to append, and the client owes
                // the storage error before any refusal of its own.
                failure = &mut self.persistence_failure, if !self.persistence_failed => {
                    self.persistence_failed = true;
                    if let Ok(failure) = failure {
                        self.stop_for_persistence(failure).await;
                        return;
                    }
                }

                // Requests first: a command's refusal has to reflect the
                // state as of now, and the event arm can be arbitrarily
                // busy during a streaming turn.
                request = self.requests.recv() => {
                    // The host asked us to stop, or dropped the session.
                    // Nothing already committed is folded first: the store
                    // has it, and the next open reads it from there.
                    if matches!(&request, Some(Request::Shutdown) | None) {
                        self.wind_down().await;
                        return;
                    }
                    // A client that keeps commands in flight would
                    // otherwise starve the two arms below for as long as it
                    // keeps going: no frame would reach any client and no
                    // turn would be reaped. Catching up here also makes the
                    // refusal below reflect the events already in the
                    // channel rather than the state before them.
                    self.catch_up().await;
                    if self.stopped {
                        // Catching up ended the session. The request is
                        // dropped unanswered, which refuses it.
                        return;
                    }
                    match request {
                        Some(Request::GoalInference { cancel, reply }) => {
                            let outcome = if cancel.is_cancelled() || reply.is_closed() {
                                Err(aj_agent::goal::GoalError::Conflict("The originating turn was cancelled.".into()))
                            } else {
                                Ok(self.admit_goal_inference())
                            };
                            let _ = reply.send(outcome);
                        }
                        Some(Request::GoalTool { action, cancel, revision, reply }) => {
                            let outcome = if cancel.is_cancelled() || reply.is_closed() {
                                Err(aj_agent::goal::GoalError::Conflict("The originating turn was cancelled.".into()))
                            } else if !matches!(action, aj_agent::goal::GoalAction::Get)
                                && revision != self.goal_revision
                            {
                                Err(aj_agent::goal::GoalError::Conflict("The user changed the goal after this inference started. Read the current goal context before updating it.".into()))
                            } else {
                                self.goal_action(action, true).await
                            };
                            let _ = reply.send(outcome);
                        }
                        Some(Request::Command { command, reply }) => {
                            let outcome = self.command(command).await;
                            let _ = reply.send(outcome);
                            if self.stopped {
                                return;
                            }
                        }
                        // Judged here, after the catch-up above, so a command
                        // or an event that arrived before this request has
                        // already moved the state this reads.
                        Some(Request::Release { reply }) => {
                            let row = if live::releasable(&self.session, &self.shared.fanout) {
                                self.row_for_release()
                            } else {
                                None
                            };
                            let Some(row) = row else {
                                let _ = reply.send(ReleaseOutcome::Declined);
                                continue;
                            };
                            self.wind_down().await;
                            let _ = reply.send(ReleaseOutcome::Released { row });
                            return;
                        }
                        Some(Request::Shutdown) | None => unreachable!("handled above"),
                    }
                },

                Some(committed) = self.events.recv() => self.on_committed(committed),

                joined = self.turns.join_next() => self.on_join(joined).await,
            }
            if self.stopped {
                return;
            }
            if std::mem::take(&mut self.task_ended) {
                self.end_unended_turns(None).await;
                if self.stopped {
                    return;
                }
                self.refresh_state();
            }
            // What this pass decided about the goal is committed before the
            // next request is taken, and the goal continues only from a
            // committed state.
            if let Err(err) = self.checkpoint_goal().await {
                self.report_goal_unsaved(err).await;
            } else if self.requests.is_empty() && self.events.is_empty() {
                if let Err(err) = self.continue_goal().await {
                    self.report_goal_unsaved(err).await;
                }
            }
        }
    }

    /// Make progress on the arms the request arm's priority skips: publish
    /// everything already on the event stream, then reap the turns that have
    /// already finished.
    ///
    /// Events before joins, because a turn's own events precede its join and
    /// the frames this task emits at the join (a cancellation notice) belong
    /// after them.
    async fn catch_up(&mut self) {
        self.drain_events();
        while let Some(joined) = self.turns.try_join_next() {
            self.on_join(joined).await;
        }
    }

    // -- events ----------------------------------------------------------

    /// Fold one item of the journal's stream. This is the only place the
    /// driver learns that the log grew.
    fn on_committed(&mut self, committed: Committed) {
        match committed {
            Committed::Entries(entries) => self.on_entries(entries),
            Committed::Event { event } => self.on_event(event),
        }
    }

    /// Fold what one write committed: account it, move the published
    /// position, and give the entries to the clients.
    fn on_entries(&mut self, entries: aj_session::Entries) {
        for placed in &entries.entries {
            self.observe_goal_entry(&placed.entry);
        }
        if let Some(seq) = entries.last_seq() {
            self.advance(seq);
        }
        // A commit stores the session, so it is no draft from here on and
        // its `Context` entry shows what the `state` said of it.
        if self.session.status().draft_context.take().is_some() {
            self.publish_state();
        }
        // Before the entries: an entry that starts a sub-agent's turn
        // stored the turn with it, and a client that is told the
        // sub-agent runs first opens the run's box as running. Told
        // after, it shows the run as one nobody runs until the `state`
        // arrives. Either order converges.
        self.refresh_state();
        let epoch = self.session.status().epoch.clone();
        self.shared.fanout.publish(Frame::Entries {
            session: self.session.id().to_string(),
            epoch,
            start: None,
            entries: entries.sent(),
        });
    }

    /// Fold one announcement of the session's stream: note what a turn's
    /// start or end means here, publish the frame, and start a wake if the
    /// event earned one.
    fn on_event(&mut self, event: AgentEvent) {
        self.observe_goal_event(&event);
        // Captured off a borrow, because `publish` below takes the
        // event by value. An agent stores its turn's end before it
        // announces it, so a sub-agent that no turn of this task drives
        // is no longer busy when its `AgentEnd` is folded here. `TaskEnd`
        // wakes whatever waits, so a task notification reaches the model
        // the moment its task finishes. `AgentEnd` only when something is
        // actually queued, because a sub-agent's initial run ends inside
        // its parent's turn and never reaches the join arm.
        let trigger = match &event {
            AgentEvent::TaskEnd { agent_id, .. } => Some((*agent_id, false)),
            AgentEvent::AgentEnd { agent_id, .. } => Some((*agent_id, true)),
            _ => None,
        };
        // Progress of work that already counts as running changes nothing
        // the published state is derived from, and there is much of it.
        let progress = matches!(
            event,
            AgentEvent::MessageUpdate { .. } | AgentEvent::ToolExecutionUpdate { .. }
        );
        self.observe_turn_bracket(&event);
        self.task_ended |= matches!(event, AgentEvent::TaskEnd { .. });
        self.publish_event(event);
        // A turn this task drives ends at its join, which is where what
        // the user asked for since a cancel is looked at.
        let asked = matches!(trigger, Some((owner, true))
            if !self.turns.is_driving(owner) && self.asked_since_cancel(owner));
        if let Some((owner, conditional)) = trigger
            && (asked || self.may_start_unasked(owner))
            && (!conditional || !self.session.waiting(owner).is_empty())
        {
            self.wake(owner);
        }
        if !progress {
            self.refresh_state();
        }
    }

    /// What the moment a turn starts or ends decides. Whether an agent is
    /// busy is not folded from these (see [`Self::is_busy`]).
    fn observe_turn_bracket(&mut self, event: &AgentEvent) {
        match event {
            AgentEvent::AgentStart {
                agent_id: AgentId::Main,
                ..
            } => self.waiting_for_input = false,
            AgentEvent::AgentEnd {
                agent_id: AgentId::Main,
                waiting,
                ..
            } => {
                let resume_pending = std::mem::take(&mut self.goal_resume_pending);
                self.waiting_for_input = *waiting && !resume_pending;
            }
            _ => {}
        }
    }

    /// Whether `agent` has a turn in flight.
    ///
    /// Every turn of the main agent is one this task drives, so the turn
    /// set answers for it, from the spawn to the join. A sub-agent also
    /// takes turns this task does not drive, inside its parent's tool call
    /// and as a background task, so for it the turn state the session
    /// holds answers as well: working from the entry that starts the turn
    /// until an entry or its agent ends it.
    fn is_busy(&self, agent: AgentId) -> bool {
        self.turns.is_driving(agent)
            || (matches!(agent, AgentId::Sub(_))
                && self.session.core.journal.turn(agent) == TurnState::Working)
    }

    /// Handle one completed turn: end the turns its task left open, wake
    /// on pending work, and surface the outcome.
    async fn on_join(&mut self, joined: Joined) {
        let Joined { agent, outcome } = joined;
        // Commit a restored child's report before folding its AgentEnd: that
        // event can wake queued input on the child and change its last message.
        if let AgentId::Sub(n) = agent
            && let Err(error) = self.finish_joined_run(n, &outcome).await
        {
            self.stop_with(turn_end_unsaved_message(&error)).await;
        }
        // Fold a turn's final events before goal accounting and publication.
        self.drain_events();
        if agent == AgentId::Main {
            self.goal.finish(&outcome);
        }
        self.end_unended_turns(Some(agent)).await;
        if self.stopped {
            return;
        }
        let result = match outcome {
            Ok(result) => result,
            Err(err) => {
                if agent == AgentId::Main {
                    self.session.status().turn_outcome = Some(aj_wire::TurnOutcome::Failed);
                }
                // A panicked turn task is fatal for the turn but not for
                // the host: other sessions keep running, and the join
                // ended its agent's turn above, so the session
                // stays usable. No wake, deliberately: it would re-enter
                // the code path that just panicked.
                self.publish_event(AgentEvent::Error {
                    agent_id: agent,
                    text: format!("agent task panicked: {err}"),
                });
                self.announce_waiting(agent);
                self.refresh_state();
                self.shared.fanout.mark_list_dirty();
                return;
            }
        };
        if agent == AgentId::Main {
            self.session.status().turn_outcome = Some(match &result {
                Ok(()) if self.waiting_for_input => aj_wire::TurnOutcome::Waiting,
                Ok(()) => aj_wire::TurnOutcome::Completed,
                Err(TurnError::Aborted) => aj_wire::TurnOutcome::Cancelled,
                Err(_) => aj_wire::TurnOutcome::Failed,
            });
        }
        // A turn that failed fatally is not followed by a wake. It may have
        // failed before it took its pending work, and a wake would then
        // fail the same way, again and again. The work waits for the user.
        let fatal = matches!(result, Err(TurnError::Fatal(_)));
        let asked = self.asked_since_cancel(agent);
        if !fatal
            && (asked || self.may_start_unasked(agent))
            && !self.session.waiting(agent).is_empty()
        {
            self.wake(agent);
        } else {
            self.announce_waiting(agent);
        }
        match result {
            Ok(()) => {}
            Err(TurnError::Aborted) => {
                // The agent already stored the aborted messages, so
                // the transcript is consistent. The notice
                // only confirms the cancel took effect.
                self.publish_event(AgentEvent::Notice {
                    agent_id: agent,
                    text: "Turn cancelled.".to_string(),
                });
            }
            // A recoverable failure already rendered in transcript order
            // from the turn's terminal response, so re-reporting it
            // would float it above events still queued behind us.
            Err(TurnError::Recoverable(_)) => {}
            // The turn that tripped the fuse fails on the same error the
            // storage frame already carries.
            Err(TurnError::Fatal(_)) if self.persistence_failed => {}
            Err(TurnError::Fatal(err)) => {
                self.publish_event(AgentEvent::Error {
                    agent_id: agent,
                    text: format!("{err}"),
                });
            }
        }
        self.refresh_state();
        self.shared.fanout.mark_list_dirty();
    }

    /// A restored run has no tool future to deliver its report. The host
    /// owns that delivery, but never takes it from a still-live caller/task.
    async fn finish_joined_run(
        &mut self,
        n: usize,
        outcome: &Result<Result<(), TurnError>, tokio::task::JoinError>,
    ) -> anyhow::Result<()> {
        let registry = &self.session.core.registry;
        let restored = registry.restored_assignment(n);
        if registry.has_caller(n) {
            return Ok(());
        }
        if self
            .session
            .core
            .task_registry
            .latest_agent_task(n)
            .is_some_and(|(_, status)| status == TaskStatus::Running)
        {
            return Ok(());
        }
        let pending = self.pending_run(n).await?;
        let Some(pending) = pending else {
            return Ok(());
        };
        let killed = restored.is_some_and(|assignment| assignment.is_cancelled());
        if !pending.background && !killed && matches!(outcome, Ok(Err(TurnError::Aborted))) {
            return Ok(());
        }
        let failure = if killed {
            Some("sub-agent assignment cancelled by user".to_owned())
        } else {
            match outcome {
                Ok(Ok(())) => None,
                Ok(Err(error)) => Some(error.to_string()),
                Err(error) => Some(format!("sub-agent task panicked: {error}")),
            }
        };
        Ok(self.finish_restored(n, failure.as_deref()).await?)
    }

    async fn pending_run(&self, n: usize) -> anyhow::Result<Option<crate::recovery::PendingRun>> {
        let read = self
            .session
            .core
            .log
            .lock()
            .await
            .branch_read(AgentId::Sub(n));
        let read = tokio::task::spawn_blocking(move || read.read()).await??;
        Ok(read
            .agent_branch(AgentId::Sub(n))
            .and_then(|branch| crate::recovery::pending_run(&branch)))
    }

    async fn finish_restored(
        &mut self,
        n: usize,
        failure: Option<&str>,
    ) -> Result<(), aj_session::SessionError> {
        let finished = self
            .session
            .core
            .journal
            .record(|log| crate::recovery::finish_restored_run(log, n, failure))
            .await?;
        if finished && let Some(assignment) = self.session.core.registry.restored_assignment(n) {
            assignment.report_committed();
        }
        if finished && self.may_start_unasked(AgentId::Main) {
            self.wake(AgentId::Main);
        }
        Ok(())
    }

    async fn kill_restored(&mut self, n: usize) -> Result<(), HostError> {
        let Some(assignment) = self.session.core.registry.restored_assignment(n) else {
            return Ok(());
        };
        assignment.cancel();
        if !self.turns.cancel(AgentId::Sub(n)) {
            self.finish_restored(n, Some("sub-agent assignment cancelled by user"))
                .await
                .map_err(internal)?;
        }
        Ok(())
    }

    /// Whether a turn may start for `agent` that the user did not ask
    /// for: for a task that ended, for input that waited, for a goal's
    /// continuation. Everything that starts a turn in reaction to
    /// something asks here first.
    ///
    /// It may not while the agent waits for the user: its turn was
    /// cancelled, cut short by a host that ended, or stopped over a
    /// failed compaction (see [`TurnState::waits_for_user`]). What is
    /// accepted for it is stored and waits with it. A prompt, a steer
    /// that starts a turn and `continue` do not ask here, and the turn
    /// they start takes what waited. Resuming a goal takes its agent out
    /// of the wait (see [`Self::goal_action`]).
    ///
    /// The state is the one the session's store holds for the agent's
    /// thread on the selected branch, so a head switch and a reopen
    /// change the answer with it.
    fn may_start_unasked(&self, agent: AgentId) -> bool {
        !self.session.is_draining() && !self.session.core.journal.turn(agent).waits_for_user()
    }

    /// Whether the user queued input for `agent` after cancelling the turn
    /// that has now ended (see [`Self::cancelling`]). Asked once, where
    /// that turn's end is handled.
    fn asked_since_cancel(&mut self, agent: AgentId) -> bool {
        !self.session.is_draining() && self.cancelling.remove(&agent) == Some(true)
    }

    /// Start a wake on `owner`: a turn that takes its pending input and
    /// task notifications. A no-op for a busy owner, whose running turn
    /// takes them, and for one with no live handle. A wake that finds
    /// nothing to deliver starts no turn and stores nothing.
    ///
    /// A caller that wakes in reaction to something asks
    /// [`Self::may_start_unasked`] first.
    fn wake(&mut self, owner: AgentId) {
        if self.is_busy(owner) {
            return;
        }
        self.prepare_goal_turn(owner, false);
        self.turns.spawn(
            &self.session.core,
            &self.shared.config,
            owner,
            TurnStart::Wake,
        );
        self.refresh_state();
    }

    /// End the turns that are stored as working and that nothing will end.
    /// An agent stores its own turn's end (see
    /// [`aj_agent::store::SessionStore::turn_ended`]), and the tool call
    /// that runs a foreground sub-agent stores the end of its run, also
    /// under a cancel, which reaches the sub-agent through the call. So
    /// this is for a turn that never got there, and it is the one place
    /// that ends a turn for its agent:
    ///
    /// - `joined`'s own, when its task panicked. It is stored as idle.
    /// - A foreground sub-agent's run whose tool call is gone without
    ///   having ended it (see
    ///   [`aj_agent::SubAgentRegistry::caller_gone`]): the call panicked,
    ///   it was dropped with a turn that did, or a failure of the store
    ///   ended it. The run is closed (see
    ///   [`crate::recovery::close_abandoned_run`]): it
    ///   gets its end record, its open tool calls are answered, and it is
    ///   stored as stopped.
    ///
    /// A run whose call lives is its call's to end, whatever the call
    /// belongs to: a turn, or a Code Mode cell that outlives the turn that
    /// opened it. A background run is its task's. A turn this task drives
    /// ends at its own join. None of them is touched here.
    ///
    /// A call goes away with the turn or with the cell it ran in, so this
    /// runs when a turn is joined, with `joined` as its agent, and after a
    /// task ended, with none.
    ///
    /// A draining session is closed for writing (see [`Self::wind_down`]),
    /// so nothing is stored for it. A turn the host stops stays marked
    /// working, as after a host that died. The next open reads the main
    /// agent's and unfinished sub-agent turns as interrupted.
    ///
    /// A write that finds the database busy is made again (see
    /// [`aj_session::Journal::set_turn`] and
    /// [`crate::recovery::close_working_run`]). One that fails ends the
    /// session (see [`Self::stop_with`]): the stored state is what says
    /// whether a sub-agent is busy, so a host that went on would hold an
    /// agent busy that no turn will ever end. The next open settles the
    /// turn as it settles one a dead host left.
    async fn end_unended_turns(&mut self, joined: Option<AgentId>) {
        let journal = self.session.core.journal.clone();
        let registry = &self.session.core.registry;
        let dropped = journal.working_subs().into_iter();
        let dropped = dropped.filter(|n| registry.caller_gone(*n));
        let left: Vec<_> = joined
            .into_iter()
            .chain(dropped.map(AgentId::Sub))
            .collect();
        for owner in left {
            if self.session.is_draining()
                || self.turns.is_driving(owner)
                || journal.turn(owner) != TurnState::Working
            {
                continue;
            }
            let ended = match owner {
                AgentId::Sub(n) if Some(owner) != joined => self.close_dropped_run(n).await,
                _ => journal
                    .set_turn(owner, TurnState::Idle)
                    .await
                    .map_err(Into::into),
            };
            if let Err(error) = ended {
                tracing::warn!("could not record that {owner:?}'s turn ended: {error:#}");
                self.stop_with(turn_end_unsaved_message(&error)).await;
            }
        }
    }

    /// Close the run of sub-agent `n`, whose tool call is gone without
    /// having ended it. The live sub-agent holds less than its thread now
    /// does, so it is let go and built from the store when it is next
    /// used.
    async fn close_dropped_run(&self, n: usize) -> anyhow::Result<()> {
        crate::recovery::close_working_run(&self.session.core.journal, n).await?;
        self.session.core.registry.remove(n);
        Ok(())
    }

    // -- publishing ------------------------------------------------------

    /// Publish something in flight to the clients. Nothing is stored for
    /// it.
    fn publish_event(&self, event: AgentEvent) {
        let epoch = self.session.status().epoch.clone();
        self.shared.fanout.publish(Frame::Event {
            session: self.session.id().to_string(),
            epoch,
            event: event.into(),
        });
    }

    /// Move the published position to `seq`, which the journal's stream
    /// just delivered, and put it on the session's row.
    ///
    /// The stream is in commit order and is the only source of positions,
    /// so `seq` is above every position published before it.
    fn advance(&self, seq: u64) {
        let last_seq = {
            let mut status = self.session.status();
            let last_seq = status.last_seq;
            status.last_seq = seq;
            status.note_activity();
            last_seq
        };
        // Checked outside the guard: a failing assert inside it would
        // poison the status mutex, and every later `status()` would panic on
        // a lock that is only there to publish frames.
        debug_assert!(
            seq > last_seq,
            "the journal's stream delivers positions in commit order: {seq} after {last_seq}",
        );
        self.shared.fanout.mark_list_dirty();
    }

    /// Publish which agents have a turn in flight, separately from the
    /// directory's session-wide activity. A yielded Main can still own
    /// running background work. Which sub-agents run is read where the
    /// frame is built (see [`LiveSession::publish_state`]).
    fn refresh_state(&self) {
        let working = self.is_busy(AgentId::Main);
        // A compaction runs inside a turn this task drives.
        let session_working = !self.turns.is_empty()
            || !self.session.core.journal.working_subs().is_empty()
            || self
                .session
                .core
                .task_registry
                .snapshot()
                .iter()
                .any(|task| task.status == TaskStatus::Running);
        let turn_interrupted =
            !working && self.session.core.journal.turn(AgentId::Main) == TurnState::Interrupted;
        let mut changed = false;
        self.session.publish_state(&self.shared.fanout, |status| {
            changed = status.session_working != session_working;
            status.session_working = session_working;
            let main_changed =
                status.working != working || status.turn_interrupted != turn_interrupted;
            status.working = working;
            status.turn_interrupted = turn_interrupted;
            if working {
                status.turn_outcome = None;
            }
            main_changed
        });
        if changed {
            self.shared.fanout.mark_list_dirty();
        }
    }

    fn publish_state(&self) {
        self.session.publish_state(&self.shared.fanout, |_| true);
    }

    /// Change the pending message of `agent`, which has a turn running or
    /// a message waiting, and publish its queue. The session's store
    /// commits the change before the message waits or stops waiting, so a
    /// queued message is one a restart still has and a withdrawn one is
    /// gone. A failed save refuses the command and changes nothing.
    async fn edit_queue(
        &self,
        agent: AgentId,
        edit: QueueEdit<'_>,
    ) -> Result<Option<String>, HostError> {
        let edited = self.session.core.journal.edit_input(agent, edit).await;
        let taken = edited.map_err(|error| not_saved("the queued message", error))?;
        self.publish_queue(agent);
        Ok(taken)
    }

    /// Take a prompt for an idle agent: start the turn that stores it as
    /// its first message, and wait for that commit. `Accepted` means the
    /// prompt is stored. A turn that fails before then refuses the
    /// command, and nothing of the prompt is stored.
    ///
    /// The prompt is never pending, so a prompt and its answer are two
    /// commits. The main agent's first prompt in a session that is not
    /// stored, or at a fork point, creates the session or branch in the
    /// transaction that stores it.
    ///
    /// A message already pending for the agent, one a reopened session
    /// found for example, takes the new content and is delivered as one message
    /// by a wake turn (see [`aj_agent::queue`] on "one message, one
    /// kind"). No `QueueUpdate` announces it then, because the turn takes
    /// it at once and a client would show it as queued for an instant. A
    /// turn that ends without having taken it announces it (see
    /// [`Self::on_join`]).
    async fn start_with(
        &mut self,
        agent: AgentId,
        content: &[UserContent],
    ) -> Result<CommandOutcome, HostError> {
        let core = &self.session.core;
        if core.resolve_agent(agent).is_none() {
            // A command picks its agent up before it prompts it. Checked
            // before the save, so a refusal leaves nothing pending.
            return Err(HostError::Internal(
                format!("{} has no live agent", agent_label(agent)).into(),
            ));
        }
        if self.session.waiting(agent).input().is_some() {
            let joined = core.journal.edit_input(agent, QueueEdit::FollowUp(content));
            joined
                .await
                .map_err(|error| not_saved("the prompt", error))?;
            return self.spawn(agent, TurnStart::Wake);
        }
        let (stored, accepted) = tokio::sync::oneshot::channel();
        let content = content.to_vec();
        let outcome = self.spawn(agent, TurnStart::Prompt { content, stored })?;
        // The turn runs on its own task and needs nothing from this one
        // to store its first message.
        match accepted.await {
            Ok(()) => Ok(outcome),
            // The turn's own failure says why, when it is joined.
            Err(_) => Err(HostError::Internal(
                "the prompt could not be saved, so nothing was started".into(),
            )),
        }
    }

    /// Tell clients of the message `agent`'s finished turn left pending,
    /// when no wake is taking it. A prompt to an idle agent is not
    /// announced when it is accepted (see [`Self::start_with`]), so this
    /// is where clients learn of one its turn did not take.
    fn announce_waiting(&self, agent: AgentId) {
        if !self.session.is_draining() && self.session.waiting(agent).input().is_some() {
            self.publish_queue(agent);
        }
    }

    /// Publish `agent`'s queue snapshot. The agent only emits this after a
    /// drain, so the host emits it on the enqueue side too and a second
    /// client learns about a message it did not queue itself.
    fn publish_queue(&self, agent: AgentId) {
        let (steering, follow_up) = self.session.waiting(agent).queued();
        self.publish_event(AgentEvent::QueueUpdate {
            agent_id: agent,
            steering,
            follow_up,
        });
    }

    /// Fold everything already on the journal's stream, without waiting
    /// for the event arm to be polled.
    ///
    /// Never needed for the order of positions, which the stream fixes. A
    /// caller drains because something it does next has to come after what
    /// is already committed: a frame it publishes itself, a decision it
    /// takes on the folded state, or a stream it is about to close.
    fn drain_events(&mut self) {
        while let Ok(committed) = self.events.try_recv() {
            self.on_committed(committed);
        }
    }

    // -- commands --------------------------------------------------------

    async fn command(&mut self, command: Command) -> Result<CommandOutcome, HostError> {
        match command {
            Command::Goal(request) => self
                .goal_request(request)
                .await
                .map(CommandOutcome::Goal)
                .map_err(goal::host_error),
            Command::Prompt { agent, content } => {
                self.pick_up(agent).await?;
                self.prompt(agent, content).await
            }
            Command::Steer { agent, text } => {
                self.pick_up(agent).await?;
                self.steer(agent, text).await
            }
            Command::Cancel { agent } => {
                if let AgentId::Sub(n) = agent
                    && self
                        .session
                        .core
                        .log
                        .lock()
                        .await
                        .sub_agent_ids()
                        .contains(&n)
                {
                    self.require_owned_agent(agent).await?;
                }
                // The cancel touches no store and comes first, so nothing
                // the store refuses can keep the turn running.
                let outcome = self.cancel(agent);
                if agent == AgentId::Main && self.turns.owns_assignments(agent) {
                    for (n, _) in self.session.core.registry.restored_assignments() {
                        if let Err(error) = self.kill_restored(n).await {
                            self.stop_with(format!(
                                "Could not end a cancelled assignment: {error}"
                            ))
                            .await;
                            return Err(error);
                        }
                    }
                }
                if outcome.is_ok() && self.is_busy(agent) {
                    self.cancelling.entry(agent).or_insert(false);
                }
                if agent == AgentId::Main {
                    self.pause_goal();
                }
                outcome
            }
            Command::KillAgent { agent } => {
                if let AgentId::Sub(n) = agent
                    && self
                        .session
                        .core
                        .log
                        .lock()
                        .await
                        .sub_agent_ids()
                        .contains(&n)
                {
                    self.require_owned_agent(agent).await?;
                }
                if let AgentId::Sub(n) = agent
                    && self.session.core.registry.restored_assignment(n).is_some()
                {
                    self.kill_restored(n).await?;
                    return Ok(CommandOutcome::Accepted);
                }
                self.kill_agent(agent).await
            }
            Command::Queue(op) => self.queue_op(op).await,
            Command::Compact { instructions } => self.compact(instructions),
            Command::Settings(change) => self.settings(change).await,
            Command::Account { provider, account } => self.account(provider, account).await,
            Command::Env { key, value } => self.environment(key, value).await,
            Command::Tag { tag } => self.tag(tag).await,
            Command::Archive { archived } => self.archive(archived).await,
            Command::Head { target, changes } => self.head_switch(target, changes).await,
            Command::KillTask { task } => self.kill_task(task),
            Command::Continue => self.continue_turn().await,
        }
    }

    async fn require_owned_agent(&self, agent: AgentId) -> Result<(), HostError> {
        if let AgentId::Sub(n) = agent {
            let log = self.session.core.log.lock().await;
            if !log.owns_sub_agent(n) {
                let reason = if log.latest_leaf(AgentId::Sub(n)).is_some() {
                    format!(
                        "Sub-agent {n} is not owned by this branch. Switch to its owning branch to control it."
                    )
                } else {
                    format!("Sub-agent {n} has no run on this branch")
                };
                return Err(HostError::Conflict { reason });
            }
        }
        Ok(())
    }

    /// Make `agent` one this process can drive. The main agent always is.
    /// A sub-agent it holds no live agent for, one spawned by an earlier
    /// process or dropped at a head switch, is built from its stored run.
    /// One the selected branch shows no run of is refused.
    async fn pick_up(&self, agent: AgentId) -> Result<(), HostError> {
        self.require_owned_agent(agent).await?;
        let AgentId::Sub(n) = agent else {
            return Ok(());
        };
        let core = &self.session.core;
        if core.registry.get(n).is_some() {
            return Ok(());
        }
        let config = {
            let config = self.shared.config.lock().expect("config mutex poisoned");
            config.clone()
        };
        // The run is read from the store off the async threads, with the
        // log lock released. This task is the one that moves the head and
        // builds agents, so the branch is still the one the read was
        // planned for.
        let (read, system_prompt) = {
            let log = core.log.lock().await;
            (log.branch_read(agent), log.system_prompt())
        };
        let system_prompt = system_prompt.map_err(internal)?.unwrap_or_default();
        let runs = tokio::task::spawn_blocking(move || read.read())
            .await
            .map_err(internal)?
            .map_err(internal)?;
        let restore = self.shared.restore.as_ref();
        match core.rebuild_sub_agent(&runs, &system_prompt, n, &config, restore) {
            Some(_) => Ok(()),
            None => Err(HostError::Conflict {
                reason: format!("{} has no run on this branch", agent_label(agent)),
            }),
        }
    }

    /// The submit gesture. An idle agent's turn stores the prompt as its
    /// first message (see [`Self::start_with`]). Behind a running turn it
    /// is saved pending and waits as a follow-up.
    async fn prompt(
        &mut self,
        agent: AgentId,
        content: Vec<UserContent>,
    ) -> Result<CommandOutcome, HostError> {
        let text = text_only(&content);
        if text.as_deref().is_some_and(str::is_empty) || content.is_empty() {
            return Err(HostError::Invalid("the prompt is empty".to_string()));
        }
        let attached = text.is_none();
        // A text-only prompt is one trimmed block of text, as a typed
        // submit sends it.
        let content = text.map_or(content, |text| vec![UserContent::text(text)]);
        if !self.is_busy(agent) {
            return self.start_with(agent, &content).await;
        }
        if attached {
            // The pending-message box shows text and a withdrawal hands
            // back text, so a client could neither show a waiting
            // attachment nor take it back. Refusing beats that.
            return Err(HostError::Conflict {
                reason: "attachments cannot be queued while the agent is busy".to_string(),
            });
        }
        self.edit_queue(agent, QueueEdit::FollowUp(&content))
            .await?;
        self.note_asked(agent);
        Ok(CommandOutcome::Accepted)
    }

    /// The steer gesture: while busy, queue as steering, or promote the
    /// pending follow-up when there is no text. While idle there is nothing
    /// to steer yet, so text is a prompt.
    async fn steer(&mut self, agent: AgentId, text: String) -> Result<CommandOutcome, HostError> {
        let text = text.trim().to_string();
        if self.is_busy(agent) {
            let edit = if text.is_empty() {
                QueueEdit::Promote
            } else {
                QueueEdit::Steer(&text)
            };
            self.edit_queue(agent, edit).await?;
            self.note_asked(agent);
            return Ok(CommandOutcome::Accepted);
        }
        if text.is_empty() {
            return Ok(CommandOutcome::Accepted);
        }
        self.start_with(agent, &[UserContent::text(text)]).await
    }

    /// Note that the user queued input for busy `agent`, which matters
    /// when they cancelled its turn before (see [`Self::cancelling`]).
    fn note_asked(&mut self, agent: AgentId) {
        if let Some(asked) = self.cancelling.get_mut(&agent) {
            *asked = true;
        }
    }

    /// Route a cancel to the mechanism that owns `agent`'s turn.
    ///
    /// `Accepted` means the owner was signalled to end the turn, or the turn
    /// had already ended. A running mark with no owner is refused and logged
    /// so neither the wire answer nor the host's invariant tripwire claims a
    /// cancellation happened when no mechanism could perform it.
    fn cancel(&self, agent: AgentId) -> Result<CommandOutcome, HostError> {
        // A driven turn first, so a sub-agent's independent continuation
        // keeps its direct route.
        if self.turns.cancel(agent) {
            return Ok(CommandOutcome::Accepted);
        }
        if let AgentId::Sub(n) = agent
            && let Some(assignment) = self.session.core.registry.assignment(n)
        {
            assignment.interrupt();
            return Ok(CommandOutcome::Accepted);
        }
        // A detached background run belongs to the task registry, not to any
        // turn. Delegating a Running entry to the kill path gives both
        // gestures the same conclusion, notice, status, and parked usage. A
        // terminal entry closes the completion race: its AgentEnd may still
        // be queued, but the registry already says there is nothing to end.
        if let AgentId::Sub(n) = agent
            && let Some((task, status)) = self.session.core.task_registry.latest_agent_task(n)
        {
            return if status == TaskStatus::Running {
                self.kill_task(task)
            } else {
                Ok(CommandOutcome::Accepted)
            };
        }
        if self.is_busy(agent) {
            // Stored as working, owned by neither a turn nor a task: no
            // mechanism here can end it. Reachable only through a turn
            // that was dropped without its end stored, before the main
            // turn's join ends it, which is why it refuses out loud
            // instead of accepting.
            // The refusal is logged as well as returned, so the invariant
            // leaves a trace even if the client disconnects before rendering
            // the reason.
            let agent = agent_label(agent);
            tracing::warn!("a cancel of {agent} found a running mark no turn or task owns");
            return Err(HostError::Conflict {
                reason: format!("{agent} is marked running but no turn or task owns it"),
            });
        }
        Ok(CommandOutcome::Accepted)
    }

    async fn kill_agent(&mut self, agent: AgentId) -> Result<CommandOutcome, HostError> {
        let AgentId::Sub(n) = agent else {
            return Err(HostError::Invalid(
                "the main agent is not a kill target".into(),
            ));
        };
        if let Some(assignment) = self.session.core.registry.assignment(n) {
            assignment.cancel();
            return Ok(CommandOutcome::Accepted);
        }
        if self.session.core.journal.turn(agent) == TurnState::Interrupted
            && self
                .pending_run(n)
                .await
                .map_err(|error| HostError::Internal(error.into_boxed_dyn_error()))?
                .is_some_and(|run| run.background)
        {
            self.finish_restored(n, Some("sub-agent assignment cancelled by user"))
                .await
                .map_err(internal)?;
            return Ok(CommandOutcome::Accepted);
        }
        self.cancel(agent)
    }

    async fn queue_op(&self, op: QueueOp) -> Result<CommandOutcome, HostError> {
        Ok(match op {
            QueueOp::Remove { agent } => {
                let pending = self.session.waiting(agent).input();
                if pending.is_some_and(|(_, input)| input.has_attachments()) {
                    // A withdrawal hands back text. Taking the message
                    // would drop its attachment without a word.
                    return Err(HostError::Conflict {
                        reason: "the pending message has an attachment, which cannot be \
                                 pulled back. Continue sends it, and clearing the queue \
                                 discards it"
                            .to_string(),
                    });
                }
                let text = self.edit_queue(agent, QueueEdit::Withdraw).await?;
                // Handed back so a client can restore it to its editor,
                // which is what the local dequeue gesture does.
                CommandOutcome::Withdrawn(text)
            }
            QueueOp::Clear => {
                // Session-wide, so every agent that has
                // something queued gets its own `QueueUpdate`: a client
                // tracks the queues per agent and would otherwise keep
                // showing the ones it was not told about.
                for (agent, waiting) in self.session.core.journal.all_waiting() {
                    if waiting.input().is_some() {
                        self.edit_queue(agent, QueueEdit::Withdraw).await?;
                    }
                }
                CommandOutcome::Accepted
            }
        })
    }

    /// Continue every interrupted turn of the selected branch, for the
    /// main agent and for sub-agents alike. Which those are is read from
    /// the turn states the session's store holds, so a head switch
    /// changes the answer with the branch. Returns whether any turn
    /// started.
    async fn resume_interrupted(&mut self) -> Result<bool, HostError> {
        let mut resumed = false;
        let mut interrupted = self.session.core.journal.interrupted();
        // Child turns may finish before the parent starts, but no parent
        // inference can run until its foreground reports are committed.
        interrupted.sort_by_key(|agent| matches!(agent, AgentId::Main));
        for agent in interrupted {
            if self.is_busy(agent) {
                continue;
            }
            self.pick_up(agent).await?;
            self.spawn(agent, TurnStart::Continue)?;
            resumed = true;
        }
        Ok(resumed)
    }

    /// Rebuild the selected branch's outstanding work while it is quiesced.
    async fn restore_branch_runs(&self) -> Result<Vec<String>, HostError> {
        let left = self
            .session
            .core
            .log
            .lock()
            .await
            .sub_agents_with_work()
            .map_err(internal)?;
        let mut notices = Vec::new();
        for sub in left {
            if self.session.core.registry.get(sub.agent_id).is_some() {
                continue;
            }
            let restored = self
                .session
                .core
                .journal
                .record(|log| crate::recovery::restore_sub_agent(log, sub.agent_id))
                .await
                .map_err(anyhow::Error::from);
            let restored = match restored {
                Ok(_) => self
                    .pick_up(AgentId::Sub(sub.agent_id))
                    .await
                    .map_err(anyhow::Error::from),
                Err(error) => Err(error),
            };
            if let Err(error) = restored {
                crate::recovery::skip_or_fail(sub.agent_id, error)
                    .map_err(|error| HostError::Internal(error.into_boxed_dyn_error()))?;
                notices.push(crate::recovery::skipped_notice(sub.agent_id));
            }
        }
        Ok(notices)
    }

    /// Whether the main thread leaves input the model never
    /// answered.
    async fn main_turn_unanswered(&self) -> bool {
        let read = self
            .session
            .core
            .log
            .lock()
            .await
            .branch_read(AgentId::Main);
        let branch = match tokio::task::spawn_blocking(move || read.read()).await {
            Ok(Ok(read)) => read.agent_branch(AgentId::Main),
            Ok(Err(error)) => {
                tracing::warn!("could not read the main thread: {error}");
                None
            }
            Err(error) => {
                tracing::warn!("could not read the main thread: {error}");
                None
            }
        };
        branch.is_some_and(|branch| turn_unanswered(&branch))
    }

    /// The Continue gesture: resume the interrupted turns, of the main
    /// agent and of sub-agents, or else deliver pending work left without
    /// a turn. The host decides which applies, so a client can offer the
    /// action without tracking that.
    async fn continue_turn(&mut self) -> Result<CommandOutcome, HostError> {
        let resumed = self.resume_interrupted().await?;
        if self.is_busy(AgentId::Main) {
            // Busy with the turn this just resumed, or with its own while
            // a sub-agent's was resumed.
            return match resumed {
                true => Ok(CommandOutcome::Accepted),
                false => Err(HostError::Conflict {
                    reason: "a turn is running".to_string(),
                }),
            };
        }
        // A turn can be cut short on a branch the session only came to by
        // a head switch, which the open did not see.
        if self.main_turn_unanswered().await {
            return self.spawn(AgentId::Main, TurnStart::Continue);
        }
        // Work that waited across a finished turn has no turn to ride on.
        if !self.session.waiting(AgentId::Main).is_empty() {
            return self.spawn(AgentId::Main, TurnStart::Wake);
        }
        if resumed {
            return Ok(CommandOutcome::Accepted);
        }
        Err(HostError::Conflict {
            reason: "the last turn finished, so there is nothing to continue".to_string(),
        })
    }

    fn compact(&mut self, instructions: Option<String>) -> Result<CommandOutcome, HostError> {
        if self.is_busy(AgentId::Main) {
            return Err(HostError::Conflict {
                reason: "a turn is running".to_string(),
            });
        }
        self.spawn(
            AgentId::Main,
            TurnStart::Compact {
                reason: aj_agent::events::CompactionReason::Manual,
                instructions,
            },
        )
    }

    /// Set the session's tag and put the new label on its row.
    ///
    /// The write happens here rather than at the host's surface because this
    /// task holds the session's advisory lock: a tag materializes like any
    /// other command so that two writers of one store cannot interleave on a
    /// session's label. It goes through the log, which commits the label of a
    /// stored session and keeps that of a session not stored yet in its
    /// draft, which the session's first input stores.
    ///
    /// A tag is display metadata and nothing else, so it appends no log entry
    /// and publishes no `state` frame. The session list is where it surfaces,
    /// which is why it requests an immediate directory publish.
    async fn tag(&self, tag: Option<String>) -> Result<CommandOutcome, HostError> {
        let journal = &self.session.core.journal;
        let set = journal.record(|log| log.set_tag(tag.as_deref())).await;
        set.map_err(|error| not_saved("the label", error))?;
        // After the write, so a label that would not be written leaves the
        // row saying what the store still says.
        self.session.status().tag = tag;
        self.shared.fanout.request_list_publish();
        Ok(CommandOutcome::Accepted)
    }

    /// Set the session's archived bit and put it on its row.
    ///
    /// Here and through the log for the reasons [`Self::tag`] gives: this
    /// task holds the session's advisory lock, which is what orders two
    /// writers of one store on a session's bit.
    ///
    /// The bit is display metadata and nothing else, so this appends no log
    /// entry, publishes no `state` frame, and touches nothing about the
    /// session's life: a session working through a turn goes on working,
    /// archived. Nothing else in this driver writes it either, so a prompt to
    /// an archived session leaves it archived.
    async fn archive(&self, archived: bool) -> Result<CommandOutcome, HostError> {
        let journal = &self.session.core.journal;
        let set = journal.record(|log| log.set_archived(archived)).await;
        set.map_err(|error| not_saved("the archive marker", error))?;
        // After the write, so a bit that would not be written leaves the
        // row saying what the store still says.
        self.session.status().archived = archived;
        self.shared.fanout.request_list_publish();
        Ok(CommandOutcome::Accepted)
    }

    fn kill_task(&self, task: TaskId) -> Result<CommandOutcome, HostError> {
        if !self.session.core.task_registry.kill(task) {
            return Err(HostError::UnknownTask(task));
        }
        // Idempotent for a task that already finished: firing its completed
        // driver's token has no remaining observer.
        Ok(CommandOutcome::Accepted)
    }

    fn spawn(&mut self, agent: AgentId, start: TurnStart) -> Result<CommandOutcome, HostError> {
        self.prepare_goal_turn(agent, matches!(&start, TurnStart::Goal(_)));
        if !self
            .turns
            .spawn(&self.session.core, &self.shared.config, agent, start)
        {
            // A command picks its agent up before it starts a turn on it.
            return Err(HostError::Internal(
                format!("{} has no live agent", agent_label(agent)).into(),
            ));
        }
        self.refresh_state();
        self.shared.fanout.mark_list_dirty();
        Ok(CommandOutcome::Accepted)
    }

    fn validate_settings_persistence(&self, change: &SettingsChange) -> Result<(), HostError> {
        if change.persist != PersistAction::None && change.agent != AgentId::Main {
            return Err(HostError::Invalid(
                "sub-agent settings cannot persist defaults".into(),
            ));
        }
        if matches!(
            change.persist,
            PersistAction::ProjectSet | PersistAction::ProjectClear
        ) && self
            .shared
            .layers
            .lock()
            .expect("config layers mutex poisoned")
            .project_path
            .is_none()
        {
            return Err(HostError::Invalid(
                "Project settings need a git repository on the host.".into(),
            ));
        }
        Ok(())
    }

    /// Apply a settings change and publish the refreshed `state`. The
    /// change's entry, when one is stored, reaches the clients as a commit
    /// and shows the change. A change that stored none is confirmed in
    /// the answer, to the client that asked.
    ///
    /// A change that did not apply is an error, never an acceptance: the
    /// host staged nothing and has nothing to publish, and a client told
    /// "accepted" would show settings this host never adopted.
    async fn settings(&mut self, change: SettingsChange) -> Result<CommandOutcome, HostError> {
        self.validate_settings_persistence(&change)?;
        let SettingsChange {
            agent,
            persist,
            axis,
        } = change;
        self.pick_up(agent).await?;
        let core = &self.session.core;
        let shared = &self.shared;
        let target = axis.model_target();
        if target == crate::settings::ModelTarget::Oracle && agent != AgentId::Main {
            return Err(HostError::Invalid(
                "Oracle settings belong to the session".into(),
            ));
        }
        let outcome: ConfirmOutcome = match (axis, agent) {
            (
                SettingsAxis::Thinking(level) | SettingsAxis::OracleThinking(level),
                AgentId::Main,
            ) => {
                crate::settings::confirm_thinking(
                    target,
                    level,
                    persist,
                    &core.run_config,
                    &shared.config,
                    &shared.layers,
                    core,
                )
                .await
            }
            (SettingsAxis::Thinking(level), AgentId::Sub(n)) => {
                let tracked = self.sub_settings(n).await.model.and_then(|key| {
                    self.shared
                        .catalog
                        .iter()
                        .find(|info| info.provider == key.0 && info.id == key.1)
                        .cloned()
                        .map(Arc::new)
                });
                crate::settings::confirm_thinking_for_sub(level, n, tracked, core).await
            }
            (SettingsAxis::ThinkingDisplay(display), AgentId::Main) => {
                crate::settings::confirm_thinking_display_for_main(
                    display,
                    persist,
                    &core.run_config,
                    &shared.config,
                    &shared.layers,
                )
            }
            (SettingsAxis::Model(info) | SettingsAxis::OracleModel(info), AgentId::Main) => {
                crate::settings::confirm_model(
                    target,
                    info,
                    persist,
                    &shared.auth,
                    &core.run_config,
                    &shared.config,
                    &shared.layers,
                    core,
                )
                .await
            }
            (SettingsAxis::Model(info), AgentId::Sub(n)) => {
                let speed = self
                    .sub_settings(n)
                    .await
                    .speed
                    .as_deref()
                    .and_then(aj_models::speed_from_name)
                    .flatten();
                crate::settings::confirm_model_for_sub(&info, n, &shared.auth, speed, core).await
            }
            (SettingsAxis::Speed(speed), AgentId::Main) => {
                crate::settings::confirm_speed(
                    speed,
                    persist,
                    &core.run_config,
                    &shared.config,
                    &shared.layers,
                    core,
                )
                .await
            }
            (SettingsAxis::Speed(speed), AgentId::Sub(n)) => {
                let tracked = self.sub_settings(n).await.model.and_then(|key| {
                    self.shared
                        .catalog
                        .iter()
                        .find(|info| info.provider == key.0 && info.id == key.1)
                        .cloned()
                        .map(Arc::new)
                });
                crate::settings::confirm_speed_for_sub(speed, n, tracked, core).await
            }
            (
                SettingsAxis::Verbosity(verbosity) | SettingsAxis::OracleVerbosity(verbosity),
                AgentId::Main,
            ) => {
                crate::settings::confirm_verbosity(
                    target,
                    verbosity,
                    persist,
                    &core.run_config,
                    &shared.config,
                    &shared.layers,
                    core,
                )
                .await
            }
            (
                SettingsAxis::OracleModel(_)
                | SettingsAxis::OracleThinking(_)
                | SettingsAxis::OracleVerbosity(_)
                | SettingsAxis::ThinkingDisplay(_)
                | SettingsAxis::Verbosity(_),
                AgentId::Sub(n),
            ) => {
                // Malformed rather than unservable: these axes are
                // session-wide, so no host could serve this request.
                return Err(HostError::Invalid(format!(
                    "thinking display and verbosity are session-wide and cannot be set for agent {n}"
                )));
            }
        };
        if !outcome.applied {
            return Err(HostError::Unsupported(outcome.notice));
        }

        // Fold the change's commit now, so it is published before the
        // `state` frame below and before the command is answered.
        self.drain_events();
        let confirmation = outcome.unstored().then(|| outcome.notice.clone());
        let incomplete = (!outcome.notes.is_empty()).then(|| {
            format!(
                "Current-session setting applied. {}",
                outcome.notes.join(" ")
            )
        });
        for note in outcome.notes {
            // A failed config write is a live-only diagnostic: no entry
            // records it, so a client that attaches later does not see it.
            self.publish_event(AgentEvent::Warning {
                agent_id: agent,
                text: format!("Current-session setting applied. {note}"),
            });
        }
        let (settings, oracle_settings) = settings_of(&self.session.core.run_config);
        self.session.publish_state(&self.shared.fanout, |status| {
            status.settings = settings;
            status.oracle_settings = oracle_settings;
            true
        });
        for text in outcome.notices {
            self.publish_event(AgentEvent::Notice {
                agent_id: agent,
                text,
            });
        }
        Ok(match (incomplete, confirmation) {
            // The diagnostic says the setting applied.
            (Some(incomplete), _) => CommandOutcome::Incomplete(incomplete),
            (None, Some(confirmation)) => CommandOutcome::Confirmed(confirmation),
            (None, None) => CommandOutcome::Accepted,
        })
    }

    async fn account(
        &mut self,
        provider: String,
        account: Option<String>,
    ) -> Result<CommandOutcome, HostError> {
        crate::model::validate_account_selection(&self.shared.auth, &provider, account.as_deref())
            .await
            .map_err(HostError::Invalid)?;
        let choices = self
            .session
            .core
            .run_config
            .lock()
            .expect("run config mutex poisoned")
            .accounts
            .clone();
        if choices.get(&provider) == account {
            return Ok(CommandOutcome::Accepted);
        }
        let selection = match account.as_deref() {
            None => "Provider default".to_string(),
            Some("") => "Unnamed account".to_string(),
            Some(label) => format!("{label:?}"),
        };
        let confirmation = format!("{provider} account: {selection}.");
        let journal = &self.session.core.journal;
        let entry = journal
            .record(|log| {
                log.append(
                    AgentId::Main,
                    LogEntryKind::AccountChange {
                        provider: provider.to_string(),
                        account: account.as_deref().map(str::to_string),
                    },
                )
            })
            .await
            .map_err(internal)?;
        choices.set(&provider, account.clone());
        // The change's commit goes out before the `state` frame.
        self.drain_events();
        self.publish_state();
        Ok(confirmed(&entry, confirmation))
    }

    async fn environment(
        &mut self,
        key: String,
        value: Option<String>,
    ) -> Result<CommandOutcome, HostError> {
        // Validate removals too, without ever putting a value into a notice.
        aj_session::validate_session_env(&std::collections::BTreeMap::from([(
            key.clone(),
            value.clone().unwrap_or_default(),
        )]))
        .map_err(|err| HostError::Invalid(err.to_string()))?;
        self.require_idle()?;
        let changed = self
            .session
            .core
            .journal
            .record(|log| {
                // The branch's state entries, which are few.
                let current = log.state()?.session_env().cloned().unwrap_or_default();
                let mut env = current.clone();
                match &value {
                    Some(value) => {
                        env.insert(key.clone(), value.clone());
                    }
                    None => {
                        env.remove(&key);
                    }
                }
                if env == current {
                    return Ok(None);
                }
                let entry =
                    log.append(AgentId::Main, LogEntryKind::EnvChange { env: env.clone() })?;
                Ok(Some((env, entry)))
            })
            .await
            .map_err(internal)?;
        let Some((env, entry)) = changed else {
            return Ok(CommandOutcome::Accepted);
        };
        self.session.core.agent.lock().await.set_session_env(env);
        // The change's commit goes out before the `state` frame.
        self.drain_events();
        self.publish_state();
        self.shared.fanout.mark_list_dirty();
        Ok(confirmed(&entry, "Session environment changed".to_string()))
    }

    /// A child's spawn snapshot and recorded edits, without taking its agent
    /// lock, which may be held for a running turn. Staged overrides take
    /// precedence when applying a setting to that child.
    async fn sub_settings(&self, n: usize) -> aj_session::SessionSettings {
        let read = self.session.core.log.lock().await;
        let read = read.branch_read(AgentId::Sub(n));
        let settings = match tokio::task::spawn_blocking(move || read.read()).await {
            Ok(Ok(read)) => read.agent_branch(AgentId::Sub(n)).map(|run| run.settings()),
            Ok(Err(error)) => {
                tracing::warn!("could not read sub-agent {n}'s run: {error}");
                None
            }
            Err(error) => {
                tracing::warn!("could not read sub-agent {n}'s run: {error}");
                None
            }
        };
        settings.unwrap_or_default()
    }

    fn require_idle(&self) -> Result<(), HostError> {
        let (agents, tasks) = self.running_work();
        if agents + tasks > 0 {
            return Err(HostError::Conflict {
                reason: format!("{agents} agents and {tasks} background tasks are still running"),
            });
        }
        Ok(())
    }

    /// Driven turns and running agent runs, and every other running task.
    fn running_work(&self) -> (usize, usize) {
        let snapshot = self.session.core.task_registry.snapshot();
        running_work_counts(
            self.turns.driven(),
            snapshot.iter().map(|task| (&task.kind, task.status)),
        )
    }

    /// Refuse a head switch unless the session is quiesced: nothing
    /// runs for any agent, and no queued message waits to be delivered.
    ///
    /// Live work therefore exists only on the thread the session is
    /// on, and a switch has nothing to carry over, let go of or take up.
    /// The refusal names what is in the way and how to clear it.
    ///
    /// A task notification that waits is no reason to refuse. An agent
    /// that waits for the user takes none by itself, so a refusal would
    /// make the user run the model before they could leave the branch.
    /// The notification stays stored with the thread it was filed on, as
    /// it does when the session is opened on another branch, and a turn
    /// on that thread takes it.
    fn require_quiesced(&self) -> Result<(), HostError> {
        let core = &self.session.core;
        let (agents, tasks) = self.running_work();
        let mut blocking = Vec::new();
        if agents + tasks > 0 {
            blocking.push(format!(
                "{agents} agents and {tasks} background tasks are still running: \
                 wait for them or stop them"
            ));
        }
        // Continue delivers the main agent's waiting work. A sub-agent's is
        // delivered by its next turn, which a message to it starts.
        let waiting = core.journal.all_waiting();
        if waiting.iter().any(|(_, waiting)| waiting.input().is_some()) {
            blocking.push(
                "a queued message is waiting: withdraw it, or deliver it with Continue \
                 (for a sub-agent, by sending it a message)"
                    .into(),
            );
        }
        if blocking.is_empty() {
            return Ok(());
        }
        Err(HostError::Conflict {
            reason: format!("the branch was not switched. {}", blocking.join(". ")),
        })
    }

    /// `target` is a read of the branch the head is to move to.
    async fn prepare_head(
        &self,
        target: &aj_session::LogSnapshot,
        changes: &aj_wire::BranchChanges,
    ) -> Result<
        (
            crate::session_setup::RunConfigSnapshot,
            std::collections::BTreeMap<String, String>,
        ),
        HostError,
    > {
        let env = target.session_env().cloned().unwrap_or_default();
        aj_session::validate_session_env(&env)
            .map_err(|err| HostError::Invalid(err.to_string()))?;
        let settings = target.agent_branch(AgentId::Main);
        let settings = settings.map(|branch| branch.settings()).unwrap_or_default();
        let run = self
            .session
            .core
            .run_config
            .lock()
            .expect("run config mutex poisoned")
            .clone();
        let run = super::head::prepare(run, &settings, &self.shared, changes).await?;
        Ok((run, env))
    }

    /// Switch the session's head to `target`, in place.
    ///
    /// Refused unless the session is quiesced (see
    /// [`Self::require_quiesced`]): a mid-turn switch would let the running
    /// turn persist onto the wrong branch, and a queued message is not left
    /// behind on a branch the session is no longer on. On success the state
    /// that belonged to the branch being left is reset, the agent is
    /// reseeded from the new branch, a fresh epoch is minted and `reset`
    /// published.
    ///
    /// The switch happens whole or not at all. Everything that can be
    /// refused comes before the head moves, and a refusal there leaves the
    /// session as it was. Moving the head is the point of no return. The
    /// one fallible step after it is the write of what the switch appends
    /// to the branch it lands on, which needs the head there. If that
    /// fails, the log is on the new branch and nothing else is, so the
    /// session is ended as after a storage failure ([`Self::stop_with`])
    /// and clients open it again from what is stored. Every later step
    /// only changes memory and cannot fail.
    async fn head_switch(
        &mut self,
        target: HeadTarget,
        changes: aj_wire::BranchChanges,
    ) -> Result<CommandOutcome, HostError> {
        // Everything already on the event stream belongs to the epoch this
        // switch is about to replace. Published afterwards it would carry
        // the new epoch, which no client's epoch filter can reject, and it
        // would name positions in the history the switch just left.
        //
        // Before the check, because a drained event can start a turn (a
        // task's end wakes its owner). From the check to the head move only
        // this task could start work, and it does not: it takes no request
        // and folds no event until the switch returns.
        self.drain_events();
        self.require_quiesced()?;

        // Cloned so the guard does not borrow `self`.
        let journal = self.session.core.journal.clone();
        let switched = {
            let mut log = journal.lock().await;
            // Resolved here rather than at the caller, under the same lock
            // that moves the head: a parent read outside it could be
            // superseded by an append before the switch lands.
            let entry = resolve_head_target(&log, &target)?;
            // What the agent continues from on the target branch is read
            // from the store before the head moves, off the async threads:
            // its model context, with the settings, goal and environment
            // there. The log lock is held, so nothing is appended
            // meanwhile. An entry of the draft the agent is on has no
            // branch of its own. The head can only stay at its end.
            let read = match log.branch_read_at(&entry).map_err(internal)? {
                Some(read) => read,
                None => log.branch_read(AgentId::Main),
            };
            let landing = tokio::task::spawn_blocking(move || read.read())
                .await
                .map_err(internal)?
                .map_err(internal)?;
            let moved = match self.prepare_head(&landing, &changes).await {
                // The live evaluator belongs to the branch being left. It
                // is shut down while the switch can still be refused. Its
                // values stay, and an evaluator is built again when needed.
                Ok(prepared) => match self.shutdown_evaluator().await {
                    // Moving to a thread whose turn a host left open
                    // stores it idle. A refused move changed nothing, so a
                    // busy database is waited out as for any write.
                    Ok(()) => log
                        .record(|log| log.set_head(entry.clone()))
                        .await
                        .map(|()| prepared)
                        .map_err(|error| not_saved("the branch switch", error)),
                    Err(error) => Err(error),
                },
                Err(error) => Err(error),
            };
            let (prepared, env) = moved?;
            // The head has moved. What the switch appends to the branch it
            // lands on, in one write. At a fork point all of it joins the
            // branch's draft and is stored with the branch's first input. The
            // `reset` below makes every client read the new branch again.
            let appended = log
                .record(|log| {
                    log.in_draft(|log| {
                        let goal = crate::recovery::goal_of(&landing);
                        let goal = crate::recovery::pause_goal(log, goal)?;
                        // A fork point can sit between a tool call and its result.
                        // No task launch is left unanswered on the target: those are
                        // answered when a session opens, and none runs across a switch.
                        let main = AgentId::Main;
                        let branch = landing.agent_branch(main);
                        let mut branch = branch.expect("the head was just set");
                        if aj_session::repair_interrupted_tool_uses(log, main, &branch)? {
                            // The answers are part of the agent's context. They
                            // are few, and so is a read that follows them.
                            let answered = log.branch(main)?.agent_branch(main);
                            branch = answered.expect("repair keeps a head");
                        }
                        super::head::append_changes(log, &changes, &prepared)?;
                        Ok((goal, branch))
                    })
                })
                .await;
            // What the switch appended reports no usage.
            let usage = landing.usage_reported(AgentId::Main);
            match appended {
                Ok((goal, branch)) => Ok((log, goal, branch, usage, prepared, env)),
                Err(error) => Err(error),
            }
        };
        let (log, goal, branch, usage, prepared, env) = match switched {
            Ok(switched) => switched,
            Err(error) => {
                // The log guard is released, as the teardown needs.
                let reason = format!(
                    "Switching branches failed after the session had moved: {error}. AJ \
                     stopped the session so that it is read again from what is stored. \
                     Check which branch it is on, then switch again if needed."
                );
                self.stop_with(reason.clone()).await;
                return Err(HostError::Internal(reason.into()));
            }
        };
        {
            self.goal = goal::GoalRun::new(goal);
            self.session.core.context.set(None);
            *self
                .session
                .core
                .run_config
                .lock()
                .expect("run config mutex poisoned") = prepared;
            self.reset_branch_state();
            // Nothing is driven, so reseeding cannot race an inference request.
            {
                let mut agent = self.session.core.agent.lock().await;
                agent.reseed_transcript(branch.agent_messages());
                agent.seed_usage(usage);
                agent.set_session_env(env);
                agent.set_code_mode_store(branch.code_mode_store());
            }
            // The epoch moves under the log lock, so an attach that reads
            // the log cannot pair the new branch with the old epoch. It
            // moves before the drain below, which publishes what the
            // switch appended under the epoch it finds. A client of the
            // epoch being left drops those entries, which are rows of the
            // new branch, and reads them after the `reset`.
            self.session.status().epoch = mint_epoch();
            // The position of what the switch appended belongs to the row
            // of the branch it landed on. Nothing else is on the stream:
            // the session is quiesced and this task holds the log.
            self.drain_events();
            let mut status = self.session.status();
            status.goal = self.goal.current.clone();
            (status.settings, status.oracle_settings) = settings_of(&self.session.core.run_config);
            // The turn state is the new branch's thread's.
            status.turn_interrupted =
                self.session.core.journal.turn(AgentId::Main) == TurnState::Interrupted;
            status.note_activity();
        }
        drop(log);
        let restored_notices = match self.restore_branch_runs().await {
            Ok(notices) => notices,
            Err(error) => {
                self.stop_with(format!("Could not restore the selected branch: {error}"))
                    .await;
                return Err(error);
            }
        };
        self.drain_events();

        // The position each live stream filters against, the last one
        // its attach block covered, is left alone. The store is
        // append-only and `set_head` renumbers nothing in it, so every
        // position the new epoch publishes is above every one a block
        // covered. A draft has no positions, so one the switch gives up
        // leaves none for a later entry to take. Each client attaches
        // again on the `reset` below and reads the new branch.
        self.shared.fanout.publish(Frame::Reset {
            session: self.session.id().to_string(),
        });
        self.publish_state();
        let notices = crate::settings::speed_fallback_notices(
            &self
                .session
                .core
                .run_config
                .lock()
                .expect("run config mutex poisoned"),
        );
        for text in restored_notices.into_iter().chain(notices) {
            self.publish_event(AgentEvent::Notice {
                agent_id: AgentId::Main,
                text,
            });
        }
        self.shared.fanout.mark_list_dirty();
        Ok(CommandOutcome::Accepted)
    }

    /// Drop the per-branch state a head switch leaves behind.
    ///
    /// A session switch in the local frontend replaces the whole
    /// `SessionCore`, so it cannot carry state across a branch. A head
    /// switch keeps the core (its handles are held by an in-process
    /// client), so what would otherwise leak is dropped here. Only valid on a quiesced session, which the refusal in
    /// [`Self::head_switch`] establishes.
    ///
    /// What deliberately survives: the agent's sub-agent counter, so ids
    /// stay unique across the switch, and its accumulated usage, which
    /// records tokens this process really spent.
    fn reset_branch_state(&self) {
        self.session.status().turn_outcome = None;
        // A sub-agent the new branch does not show must not be prompted:
        // its run would grow under the new epoch, and every attached
        // client would fold it into the new branch's transcript. Dropping
        // every handle is enough, because a prompt builds the agent again
        // from its stored run, which only a branch that shows the run
        // allows (see `Self::pick_up`).
        self.session.core.registry.clear();
        // A staged override is recorded on its sub-agent's thread,
        // which is where an agent built again reads it from.
        self.session
            .core
            .sub_overrides
            .lock()
            .expect("sub overrides mutex poisoned")
            .clear();
        // The terminal entries of the branch being left. The re-attach's
        // `caught_up` carries the table and would otherwise hand a client
        // the other branch's tasks.
        self.session.core.task_registry.clear();
    }

    // -- teardown --------------------------------------------------------

    /// Shut down the main agent's live Code Mode evaluator ahead of a head
    /// switch. Nothing is driven, so the agent is free.
    async fn shutdown_evaluator(&self) -> Result<(), HostError> {
        let mut agent = self.session.core.agent.lock().await;
        agent
            .shutdown_code_mode()
            .await
            .map_err(HostError::Internal)
    }

    /// End this materialization after its log fused.
    async fn stop_for_persistence(&mut self, failure: PersistenceFailure) {
        self.stop_with(persistence_failure_message(&failure)).await;
    }

    /// End this materialization because its memory can no longer be
    /// trusted to match the store: tell every attached client once with
    /// `message`, detach them, and stop as a shutdown does. The driver loop
    /// returns once the request in hand is answered.
    ///
    /// The error frame is what makes a client let go of this materialization
    /// and ask for the session again, and the ask rebuilds it from
    /// disk because the host treats a draining entry as absent. Detaching
    /// after the frame lets the idle sweeper reap this entry.
    async fn stop_with(&mut self, message: String) {
        self.session.start_draining();
        self.shared.fanout.publish(Frame::Error {
            session: self.session.id().to_string(),
            code: PERSISTENCE_FAILED_CODE.to_string(),
            message,
        });
        self.shared.fanout.detach_all(self.session.id());
        self.wind_down().await;
        self.stopped = true;
    }

    /// Stop the session as a host that died stops it. This is the one way
    /// a host lets go: for a shutdown, a storage failure, a dropped
    /// session, and an idle release, which finds nothing running.
    ///
    /// 1. The session is closed for writing. From here the store holds
    ///    what the next open will find, and this returns no earlier than
    ///    any write that was in progress.
    /// 2. The turns are aborted where they stand. A turn that is cut
    ///    short writes no aborted message and no cancelled tool result,
    ///    which is what tells it from a turn the user cancelled. A
    ///    foreground command ends with its tool call. The turns' tokens
    ///    are fired first, for what runs outside a turn's task and only
    ///    watches the token, a provider request for example.
    /// 3. The task drivers are let go. A task record keeps running
    ///    under its row. An agent run and a Code Mode cell end. The loss
    ///    a cell announced when it started stays stored, and the next
    ///    open preserves unfinished agent runs for Continue.
    ///
    /// Nothing is recorded about any of it: not that a turn ended, not a
    /// sub-agent's end, not a goal's pause. The next open settles what is
    /// left ([`crate::recovery::recover`]).
    async fn wind_down(&mut self) {
        self.session.start_draining();
        self.session.core.journal.close();
        self.turns.cancel_all();
        self.turns.shutdown().await;
        if !crate::shutdown_background_tasks_quietly(&self.session.core.task_registry).await {
            tracing::warn!(
                session = self.session.id(),
                phase = "background task quiesce",
                "background tasks still running after the shutdown grace; forced abortable drivers while the session owner retains reap responsibility"
            );
        }
    }

    /// The row a release has to hand the store, or `None` when the session may
    /// not go after all.
    ///
    /// Read under the log lock, which this task holds along with the session's
    /// advisory lock, so the row and the stored state it describes cannot
    /// disagree and no rival writer can be between them. Nothing can append
    /// between here and the teardown either: a releasable session has no turn,
    /// no live task and nothing queued, and this task is its only appender.
    ///
    /// Every `None` here is a session that stays live, which is the safe
    /// direction. A release the host cannot record a row for would leave the
    /// session out of the directory, or leave a row that predates the
    /// materialization, and both are worse than holding the lock for another
    /// grace.
    fn row_for_release(&self) -> Option<ReleasedRow> {
        // `try_lock`, because the host holds its session map while it waits for
        // this answer: the log can be held for the length of an export render,
        // and a release that queued behind one would stall every other
        // session's materialization for as long. Declining costs one grace.
        let log = self.session.core.log.try_lock().ok()?;
        // A session not stored yet is the one condition `releasable` cannot see.
        // Releasing such a session would not hand it back to the store, which
        // does not know its id, it would drop it.
        if !log.is_durable() {
            return None;
        }
        let file = log.storage_metadata().ok()??;
        // The stamp is what this driver saw, not when the store was last
        // written: a row stamped with its own teardown reads to a client as
        // output it has not seen.
        //
        // The status lock nests under the log lock here. That is the order the
        // driver always takes them in, and nothing takes the log lock while
        // holding the status.
        let (last_activity, tag, archived) = {
            let status = self.session.status();
            (status.last_activity, status.tag.clone(), status.archived)
        };
        Some(ReleasedRow {
            file,
            last_activity,
            tag,
            archived,
        })
    }
}

/// The trimmed text of a prompt whose content is text only, `None` when it
/// carries anything else (an image, say). An empty string means the prompt
/// was blank, which the caller refuses rather than sending.
fn text_only(content: &[UserContent]) -> Option<String> {
    let mut text = String::new();
    for block in content {
        match block {
            UserContent::Text(part) => {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&part.text);
            }
            UserContent::Image(_) => return None,
        }
    }
    Some(text.trim().to_string())
}

/// Name an agent in a host refusal without exposing Rust's debug syntax.
fn agent_label(agent: AgentId) -> String {
    match agent {
        AgentId::Main => "the main agent".to_string(),
        AgentId::Sub(n) => format!("sub-agent {n}"),
    }
}

/// A change the store refused, which therefore did not happen. A busy
/// database is a state the user can wait out, so it is not an internal
/// error.
fn not_saved(what: &str, error: aj_session::SessionError) -> HostError {
    if error.is_busy() {
        return HostError::Conflict {
            reason: format!(
                "the session database is busy, so {what} was not saved. Try again in a moment"
            ),
        };
    }
    HostError::Internal(format!("{what} could not be saved: {error}").into())
}

/// The answer to a change that `entry` records: accepted when the entry is
/// stored, since a client shows the change from it. One that joined a draft
/// reaches no client, so the answer carries `confirmation` for the client
/// that asked to show itself.
fn confirmed(entry: &aj_session::EntryRef, confirmation: String) -> CommandOutcome {
    if entry.is_stored() {
        CommandOutcome::Accepted
    } else {
        CommandOutcome::Confirmed(confirmation)
    }
}

/// What clients are told when the end of a turn could not be stored.
fn turn_end_unsaved_message(error: &anyhow::Error) -> String {
    format!(
        "Saving this session failed: the end of a turn could not be stored ({error}). AJ stopped \
         the session and opens it again from what is stored."
    )
}

fn internal(err: impl std::error::Error + Send + Sync + 'static) -> HostError {
    HostError::Internal(Box::new(err))
}
