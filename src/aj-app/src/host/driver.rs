//! One driver per live thread. Its agent, turns, goal and registries stay
//! bound to that Main thread for their lifetime. Client navigation never
//! mutates them.
//!
//! The session's shared journal serializes writes and synchronously delivers
//! each thread's visible commits before returning to the writer. This driver
//! publishes them in order for its thread address. Sibling drivers progress
//! independently. Network delivery never holds a store lock.
//!
//! **Request ordering.** Requests are answered one at a time in arrival
//! order: the loop awaits a command's completion before taking the next.
//! A caller that got its acceptance therefore knows every command accepted
//! before it has already taken effect, which is what lets a client sequence
//! gestures (a settings change and then the prompt that should run under it)
//! without a barrier of its own. A slow command delays commands to this
//! thread, not its siblings. Independent reads bypass the driver.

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

use crate::host::live::{self, LiveSession, ReleaseOutcome, Request, settings_of};
use crate::host::{
    Command, CommandOutcome, HostError, HostShared, PERSISTENCE_FAILED_CODE, QueueOp, SettingsAxis,
    SettingsChange, persistence_failure_message,
};
use crate::settings::{ConfirmOutcome, PersistAction};
use crate::turn::{Joined, TurnStart, Turns, running_work_counts};

pub(super) mod goal;

#[cfg(test)]
mod compaction_tests;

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
                            if !live::releasable(&self.session, &self.shared.fanout)
                                || !self.is_stored()
                            {
                                let _ = reply.send(ReleaseOutcome::Declined);
                                continue;
                            }
                            let _ = reply.send(ReleaseOutcome::Released);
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
        self.session.publish_binding(&self.shared.fanout);
        match committed {
            Committed::Entries(entries, at) => self.on_entries(entries, at),
            Committed::Event { event } => self.on_event(event),
            Committed::BranchEvent {
                branch: thread,
                event,
            } => {
                if self.session.status().thread == Some(thread) {
                    self.on_event(event);
                }
            }
        }
    }

    /// Fold what one write committed: account it, move the published
    /// position, and give the entries to the clients.
    fn on_entries(&mut self, entries: aj_session::Entries, at: chrono::DateTime<chrono::Utc>) {
        let mut last_owned = None;
        for placed in &entries.entries {
            let owned = match placed.entry.agent() {
                Some(AgentId::Main) => Some(placed.thread) == self.session.core.journal.id(),
                Some(AgentId::Sub(n)) => self.session.core.journal.owns_sub_agent(n),
                None => false,
            };
            if owned {
                last_owned = Some((placed.seq, placed.entry.timestamp));
                self.observe_goal_entry(&placed.entry);
            }
        }
        if let Some((seq, entry_at)) = last_owned {
            self.advance(seq, at, entry_at.unwrap_or(at));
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
            thread: self.session.thread(),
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
        if let AgentId::Sub(n) = agent {
            if let Err(error) = self.settle_joined_run(n, &outcome).await {
                self.stop_with(turn_end_unsaved_message(&error)).await;
            }
            self.wake_parent_of(n);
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

    /// A sub-agent's turn ends its own run (see [`aj_agent::Run`]). This
    /// ends the run of a turn that could not: its task panicked, or the
    /// store refused the end, which is tried once more here.
    async fn settle_joined_run(
        &self,
        n: usize,
        outcome: &Result<Result<(), TurnError>, tokio::task::JoinError>,
    ) -> anyhow::Result<()> {
        let Some(run) = self.session.core.registry.run(n) else {
            return Ok(());
        };
        let store = &self.session.core.journal;
        let settled = match outcome {
            Ok(turn) => run.turn_ended(store, turn.as_ref().map(drop)).await,
            Err(error) => {
                let reason = format!("sub-agent task panicked: {error}");
                run.fail(store, &reason).await
            }
        };
        settled.map_err(|error| anyhow::anyhow!(error))
    }

    /// End the run of sub-agent `n`, which no turn of it is left to end,
    /// and let its parent hear of it.
    async fn fail_run(&mut self, n: usize, reason: &str) -> anyhow::Result<()> {
        let journal = &self.session.core.journal;
        match self.session.core.registry.run(n) {
            Some(run) => run
                .fail(journal, reason)
                .await
                .map_err(|error| anyhow::anyhow!(error))?,
            // A sub-agent this process has not built has no run object,
            // and its stored run is ended as an open ends one.
            None => {
                let report = aj_agent::failure_report(reason);
                journal
                    .record(|log| crate::recovery::fail_restored_run(log, n, &report))
                    .await?;
                if self.may_start_unasked(AgentId::Main) {
                    self.wake(AgentId::Main);
                }
            }
        }
        self.wake_parent_of(n);
        Ok(())
    }

    /// Wake the parent of sub-agent `n` for the notification the end of
    /// its run left, when no task ends to wake it.
    fn wake_parent_of(&mut self, n: usize) {
        let run = self.session.core.registry.run(n);
        if run.is_some_and(|run| run.take_parent_wake()) && self.may_start_unasked(AgentId::Main) {
            self.wake(AgentId::Main);
        }
    }

    async fn pending_run(&self, n: usize) -> anyhow::Result<Option<crate::recovery::PendingRun>> {
        let turn = self.session.core.journal.turn(AgentId::Sub(n));
        let read = self
            .session
            .core
            .journal
            .lock()
            .await
            .branch_read(AgentId::Sub(n));
        let read = tokio::task::spawn_blocking(move || read.read()).await??;
        Ok(read
            .agent_branch(AgentId::Sub(n))
            .and_then(|thread| crate::recovery::pending_run(&thread, turn)))
    }

    async fn kill_restored(&mut self, n: usize) -> Result<(), HostError> {
        let Some(assignment) = self.session.core.registry.restored_assignment(n) else {
            return Ok(());
        };
        assignment.cancel();
        // A running turn ends the run as it is cancelled.
        if !self.turns.cancel(AgentId::Sub(n)) {
            self.fail_run(n, CANCELLED_RUN)
                .await
                .map_err(internal_error)?;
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
    /// thread on this branch, so a reopen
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

    /// Settle dropped work after a turn joins or a task ends. A joined turn
    /// left working becomes idle. An abandoned foreground call is checked
    /// independently of turn state: a stopped child may still owe a report.
    /// The store preserves a successful end already committed by the child.
    ///
    /// A call in a Code Mode cell can outlive its parent's turn. Only its
    /// abandonment guard permits cleanup here. Live calls, background tasks,
    /// and host-driven turns retain ownership. Shutdown writes nothing.
    /// A refused settling write ends the session rather than losing work.
    async fn end_unended_turns(&mut self, joined: Option<AgentId>) {
        let journal = self.session.core.journal.clone();
        let registry = &self.session.core.registry;
        let mut left: Vec<_> = registry
            .ids()
            .into_iter()
            .filter(|n| registry.abandoned_call(*n))
            .map(AgentId::Sub)
            .collect();
        if let Some(joined) = joined
            && !left.contains(&joined)
        {
            left.push(joined);
        }
        for owner in left {
            if self.session.is_draining() || self.turns.is_driving(owner) {
                continue;
            }
            let ended = match owner {
                AgentId::Sub(n) if self.session.core.registry.abandoned_call(n) => {
                    self.close_dropped_run(n).await
                }
                _ if journal.turn(owner) == TurnState::Working => {
                    journal.set_turn(owner, TurnState::Idle).map_err(Into::into)
                }
                _ => continue,
            };
            if let Err(error) = ended {
                tracing::warn!("could not record that {owner:?}'s turn ended: {error:#}");
                self.stop_with(turn_end_unsaved_message(&error)).await;
            }
        }
    }

    /// Settle an abandoned call and release its retained agent. The next
    /// user action builds the child from what the store holds.
    async fn close_dropped_run(&self, n: usize) -> anyhow::Result<()> {
        crate::recovery::close_working_run(&self.session.core.journal, n).await?;
        self.session.core.registry.remove(n);
        Ok(())
    }

    // -- publishing ------------------------------------------------------

    /// Publish something in flight to the clients. Nothing is stored for
    /// it.
    fn publish_event(&self, event: AgentEvent) {
        self.session.publish_binding(&self.shared.fanout);
        let epoch = self.session.status().epoch.clone();
        self.shared.fanout.publish(Frame::Event {
            thread: self.session.thread(),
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
    fn advance(
        &self,
        seq: u64,
        at: chrono::DateTime<chrono::Utc>,
        entry_at: chrono::DateTime<chrono::Utc>,
    ) {
        let last_seq = {
            let mut status = self.session.status();
            let last_seq = status.last_seq;
            status.last_seq = seq;
            status.last_activity = at;
            status.branch_activity = entry_at;
            status.last_work = std::time::Instant::now();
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
    /// stored, or at a fork point, creates the session or thread in the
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
            Command::Tag { .. } | Command::Archive { .. } => Err(HostError::Invalid(
                "metadata commands are handled by the session host".into(),
            )),
            Command::KillTask { task } => self.kill_task(task),
            Command::Continue => self.continue_turn().await,
        }
    }

    async fn require_owned_agent(&self, agent: AgentId) -> Result<(), HostError> {
        if let AgentId::Sub(n) = agent {
            let log = self.session.core.journal.lock().await;
            if !log.owns_sub_agent(n) {
                let reason = if log.latest_leaf(AgentId::Sub(n)).is_some() {
                    format!(
                        "Sub-agent {n} is not owned by this thread. Switch to its owning thread to control it."
                    )
                } else {
                    format!("Sub-agent {n} has no run on this thread")
                };
                return Err(HostError::Conflict { reason });
            }
        }
        Ok(())
    }

    /// Make `agent` one this process can drive. The main agent always is.
    /// A sub-agent it holds no live agent for, one spawned by an earlier
    /// process is built from its stored run.
    /// One the selected thread shows no run of is refused.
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
        // builds agents, so the thread is still the one the read was
        // planned for.
        let (read, system_prompt) = {
            let log = core.journal.lock().await;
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
                reason: format!("{} has no run on this thread", agent_label(agent)),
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
            self.fail_run(n, CANCELLED_RUN)
                .await
                .map_err(internal_error)?;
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

    /// Continue every interrupted turn of the selected thread, for the
    /// main agent and for sub-agents alike. Which those are is read from
    /// the turn states this thread's store holds, so a reopen
    /// changes the answer with the thread. Returns whether any turn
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

    async fn main_turn_unanswered(&self) -> bool {
        let read = self
            .session
            .core
            .journal
            .lock()
            .await
            .branch_read(AgentId::Main);
        let thread = match tokio::task::spawn_blocking(move || read.read()).await {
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
        thread.is_some_and(|thread| turn_unanswered(&thread))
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
        // A turn can be cut short on a thread the session only came to by
        // fork preparation, before this runtime was constructed.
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
                // The thread's state entries, which are few.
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
        let read = self.session.core.journal.lock().await;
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

    // -- teardown --------------------------------------------------------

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
            thread: None,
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
    ///    foreground command is signalled as its tool call is dropped,
    ///    and is not waited for. The turns' tokens
    ///    are fired first, for what runs outside a turn's task and only
    ///    watches the token, a provider request for example.
    /// 3. The task tree is cancelled and its drivers are dropped, without
    ///    waiting. A task record keeps running under its row. An agent run
    ///    and a Code Mode cell end. The next open preserves unfinished
    ///    agent runs for Continue.
    ///
    /// Nothing is recorded about any of it: not that a turn ended, not a
    /// sub-agent's end, not a goal's pause. The next open settles what is
    /// left ([`crate::recovery::recover`]).
    async fn wind_down(&mut self) {
        self.session.start_draining();
        self.session.core.journal.close();
        self.turns.cancel_all();
        self.turns.shutdown().await;
        crate::drop_background_tasks(&self.session.core.task_registry);
    }

    /// Whether the store holds the session, which [`live::releasable`]
    /// cannot see. Releasing a session that is not stored yet would not hand
    /// it back to the store, which does not know its id. It would drop it.
    ///
    /// `try_lock`, because the host holds its session map while it waits for
    /// the answer to a release: the log can be held for the length of an
    /// export render, and a release that queued behind one would stall every
    /// other session's materialization for as long. A log that is held reads
    /// as not stored, which costs one grace.
    fn is_stored(&self) -> bool {
        let log = self.session.core.log.try_lock();
        log.is_ok_and(|log| log.is_durable())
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
        "Could not save this session: the end of a turn was not saved ({error}). The session \
         reopens from what was saved."
    )
}

const CANCELLED_RUN: &str = "sub-agent assignment cancelled by user";

fn internal_error(error: anyhow::Error) -> HostError {
    HostError::Internal(error.into_boxed_dyn_error())
}

fn internal(err: impl std::error::Error + Send + Sync + 'static) -> HostError {
    HostError::Internal(Box::new(err))
}
