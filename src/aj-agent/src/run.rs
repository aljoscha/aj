//! A sub-agent's run: the one assignment its parent gave it, from the
//! record that spawned it to the record of how it ended.
//!
//! A run outlives the turn that started it. A foreground child whose turn
//! was interrupted keeps its run, and the host drives ordinary turns on it
//! while the parent's tool call still waits. A background child's run
//! belongs to its task. After a restart neither call nor task is left, and
//! the host stands in for them.
//!
//! [`Run`] is what all of them share. It ends once, through [`Run::complete`]
//! or [`Run::fail`], which commit the end and whatever tells the parent in
//! one write and then release whoever waits. The child ends its own run
//! from the turn that produced its final response or failed. Whoever
//! started the run ends it only when no turn was left to: a kill while the
//! child sat idle, or a turn that was lost.
//!
//! At most one notification says a run ended. Who builds it depends on who
//! is left to: the run's task while its host lives, or a host that found
//! the run after its task was lost. All of them give it the same id, so the
//! store holds one whoever came first.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use tokio_util::sync::CancellationToken;

use crate::events::{AgentId, SubAgentConclusion};
use crate::message::{AgentMessage, TaskNotification, TaskNotificationKind, TaskOutcome};
use crate::store::{RunEnd, SessionStore};
use crate::tool::{TaskEventSink, TaskKind, TaskNotice, TaskStatus};
use crate::{BoxError, SubAgentOutcome, TurnError};

/// What ends a run that its user ended.
pub(crate) const CANCELLED: &str = "sub-agent assignment cancelled by user";

/// What ends a run whose first turn returned without a final response.
const NO_REPORT: &str = "its turn ended without a report";

/// How a run ended: the child's report, or why there is none.
pub type RunOutcome = Result<SubAgentOutcome, RunFailure>;

/// Why a run ended without a report.
#[derive(Debug, Clone)]
pub struct RunFailure {
    /// What went wrong, as the caller of a foreground run reads it.
    pub reason: String,
    /// Whether the run was cancelled when it ended. Decided once, so the
    /// notification and the task's status agree.
    pub cancelled: bool,
}

impl RunFailure {
    /// The report of the run's end record.
    pub fn report(&self) -> String {
        failure_report(&self.reason)
    }
}

/// The report a run's end record carries when the run failed for `reason`.
pub fn failure_report(reason: &str) -> String {
    format!("sub-agent failed: {reason}")
}

/// Who learns that the run ended, and how.
enum Report {
    /// The tool call that started the run waits for it and returns the
    /// report as its result.
    Call,
    /// The run's background task notifies the agent that started it.
    Task {
        events: TaskEventSink,
        kind: TaskKind,
    },
    /// Neither survived a restart, so the parent is notified. The parent
    /// of a `foreground` run does not go on before it is.
    Host { foreground: bool },
}

/// One run of sub-agent `child`. See the module documentation.
pub struct Run {
    child: usize,
    /// Fires when the run is ended from outside: a cancel of the turn
    /// whose call waits for it, or a kill of the child. A background run
    /// uses its task's token.
    lifetime: CancellationToken,
    /// The token of the turn the run started with.
    initial_turn: CancellationToken,
    report: Report,
    /// Held across the commit that ends the run, so it ends once.
    ending: tokio::sync::Mutex<()>,
    outcome: OnceLock<RunOutcome>,
    /// Fires once `outcome` is set.
    ended: CancellationToken,
    /// Set when the call that waited was dropped (see [`CallGuard`]).
    abandoned_call: AtomicBool,
    /// Set when the end left the parent a notification that nothing but
    /// the host will wake it for (see [`Self::take_parent_wake`]).
    parent_wake: AtomicBool,
}

impl Run {
    fn new(
        child: usize,
        lifetime: CancellationToken,
        initial_turn: CancellationToken,
        report: Report,
    ) -> Arc<Self> {
        Arc::new(Self {
            child,
            lifetime,
            initial_turn,
            report,
            ending: tokio::sync::Mutex::new(()),
            outcome: OnceLock::new(),
            ended: CancellationToken::new(),
            abandoned_call: AtomicBool::new(false),
            parent_wake: AtomicBool::new(false),
        })
    }

    /// A run whose tool call waits for it under `cancel`, its turn's token.
    pub(crate) fn call(child: usize, cancel: &CancellationToken) -> Arc<Self> {
        let lifetime = cancel.child_token();
        let initial_turn = lifetime.child_token();
        Self::new(child, lifetime, initial_turn, Report::Call)
    }

    /// A run that belongs to a background task, which `cancel` kills.
    pub(crate) fn task(
        child: usize,
        events: TaskEventSink,
        kind: TaskKind,
        cancel: CancellationToken,
    ) -> Arc<Self> {
        let report = Report::Task { events, kind };
        Self::new(child, cancel.clone(), cancel, report)
    }

    /// A run a host found unfinished, with no call or task left.
    pub(crate) fn restored(child: usize, foreground: bool) -> Arc<Self> {
        let lifetime = CancellationToken::new();
        let initial_turn = lifetime.child_token();
        Self::new(child, lifetime, initial_turn, Report::Host { foreground })
    }

    /// Whether a parent waits for this run: its call, or after a restart
    /// its next turn.
    fn is_foreground(&self) -> bool {
        matches!(
            self.report,
            Report::Call | Report::Host { foreground: true }
        )
    }

    /// How the run ended, `None` while it is open.
    pub fn outcome(&self) -> Option<&RunOutcome> {
        self.outcome.get()
    }

    pub fn is_ended(&self) -> bool {
        self.outcome.get().is_some()
    }

    /// Wait for the run's end to be committed.
    pub async fn ended(&self) {
        self.ended.cancelled().await;
    }

    /// Whether a parent still waits for this run.
    pub fn is_pending(&self) -> bool {
        self.is_foreground() && !self.is_ended() && !self.lifetime.is_cancelled()
    }

    /// Whether a restored parent still waits for this run's report. Unlike
    /// [`Self::is_pending`], a cancel does not lift this: the parent goes
    /// on only once the end is stored.
    pub fn holds_restored_parent(&self) -> bool {
        matches!(self.report, Report::Host { foreground: true }) && !self.is_ended()
    }

    /// Whether the call that waited was dropped without settling the run.
    /// The child may have ended the run all the same.
    pub fn abandoned_call(&self) -> bool {
        self.abandoned_call.load(Ordering::Acquire)
    }

    /// Whether the run's end left its parent a notification that no task
    /// announces, asked once. A host wakes the parent for it.
    pub fn take_parent_wake(&self) -> bool {
        self.parent_wake.swap(false, Ordering::AcqRel)
    }

    /// Interrupt only the turn the run started with. A turn the host
    /// drives has its own token and is interrupted by its driver.
    pub fn interrupt(&self) {
        self.initial_turn.cancel();
    }

    /// End the run from outside, and with it any turn the host drives on
    /// the child. The end is stored by that turn, or by whoever cancelled
    /// when none runs.
    pub fn cancel(&self) {
        self.lifetime.cancel();
    }

    /// Whether the run was ended from outside (see [`Self::cancel`]).
    pub fn is_cancelled(&self) -> bool {
        self.lifetime.is_cancelled()
    }

    /// A token for a further turn of the run. Interrupting that turn
    /// leaves the run and its parent alone, and cancelling the run
    /// interrupts the turn.
    pub fn turn_token(&self) -> CancellationToken {
        self.lifetime.child_token()
    }

    pub(crate) fn initial_token(&self) -> CancellationToken {
        self.initial_turn.clone()
    }

    /// Wait until the run ended or was cancelled.
    pub(crate) async fn settled(&self) {
        tokio::select! {
            _ = self.ended.cancelled() => {}
            _ = self.lifetime.cancelled() => {}
        }
    }

    /// Store `response`, the child's final response of a turn. On an open
    /// run it is the run's report: the response, the end of the run and
    /// what tells the parent are one commit. On an ended run it is a
    /// message like any other.
    pub(crate) async fn complete(
        &self,
        store: &dyn SessionStore,
        response: &AgentMessage,
    ) -> Result<(), BoxError> {
        let _ending = self.ending.lock().await;
        if self.is_ended() {
            store.message(AgentId::Sub(self.child), response).await?;
            return Ok(());
        }
        let outcome = crate::sub_agent_outcome(std::slice::from_ref(response))?;
        let notice = self.notice(Ok(&outcome));
        let end = RunEnd::Reported(response);
        store
            .sub_agent_end(self.child, end, notice.as_ref())
            .await?;
        self.end(Ok(outcome));
        Ok(())
    }

    /// End an open run that has no report, saying why. Nothing is stored
    /// for a run that ended already.
    pub async fn fail(&self, store: &dyn SessionStore, reason: &str) -> Result<(), BoxError> {
        let _ending = self.ending.lock().await;
        if self.is_ended() {
            return Ok(());
        }
        let failure = RunFailure {
            reason: reason.to_owned(),
            cancelled: self.lifetime.is_cancelled(),
        };
        let report = failure.report();
        let notice = self.notice(Err(&failure));
        let end = RunEnd::Failed(&report);
        store
            .sub_agent_end(self.child, end, notice.as_ref())
            .await?;
        self.end(Err(failure));
        Ok(())
    }

    /// End the run if the turn that ended with `outcome` ends it. A turn
    /// that stored its final response ended the run already.
    ///
    /// A cancelled run ends as cancelled, however its turn ended. An
    /// interrupted turn leaves a foreground run open: its parent still
    /// waits, and the user continues the child or kills it. A background
    /// run whose task was stopped without a kill is left open as well: its
    /// session is ending, and the next open offers to continue it. Every
    /// other failure ends the run.
    pub async fn turn_ended(
        &self,
        store: &dyn SessionStore,
        outcome: Result<(), &TurnError>,
    ) -> Result<(), BoxError> {
        let cancelled = self.lifetime.is_cancelled();
        let reason = match (&self.report, outcome) {
            (Report::Task { events, .. }, _) if cancelled && !events.kill_requested() => {
                return Ok(());
            }
            (Report::Task { .. }, Err(error)) => error.to_string(),
            (Report::Task { .. }, Ok(())) => return Ok(()),
            _ if cancelled => CANCELLED.to_owned(),
            (_, Ok(())) => return Ok(()),
            (_, Err(TurnError::Aborted)) if self.is_foreground() => return Ok(()),
            (_, Err(error)) => error.to_string(),
        };
        self.fail(store, &reason).await
    }

    /// [`Self::turn_ended`] for the turn the run started with, which runs
    /// the model. If it returns without a final response and without an
    /// error, nothing would ever end the run, so it ends here.
    pub(crate) async fn first_turn_ended(
        &self,
        store: &dyn SessionStore,
        outcome: Result<(), &TurnError>,
    ) -> Result<(), BoxError> {
        self.turn_ended(store, outcome).await?;
        match outcome {
            Ok(()) => self.fail(store, NO_REPORT).await,
            Err(_) => Ok(()),
        }
    }

    fn end(&self, outcome: RunOutcome) {
        if matches!(self.report, Report::Host { .. }) {
            self.parent_wake.store(true, Ordering::Release);
        }
        let _ = self.outcome.set(outcome);
        self.ended.cancel();
    }

    /// What the parent is told of `outcome`, for a run no call returns.
    fn notice(&self, outcome: Result<&SubAgentOutcome, &RunFailure>) -> Option<AgentMessage> {
        let n = self.child;
        match &self.report {
            Report::Call => None,
            Report::Task { events, kind } => {
                let report;
                let (status, text) = match outcome {
                    Ok(outcome) => {
                        report = crate::delivered_report(outcome.conclusion, &outcome.text);
                        (TaskStatus::Exited(Some(0)), report.as_str())
                    }
                    Err(failure) if failure.cancelled => (TaskStatus::Killed, "killed"),
                    Err(failure) => {
                        report = failure.report();
                        (TaskStatus::Exited(Some(1)), report.as_str())
                    }
                };
                Some(task_notice(n, events, kind.clone(), status, text))
            }
            Report::Host { .. } => Some(match outcome {
                Ok(outcome) => run_report_notice(n, outcome.conclusion, &outcome.text),
                Err(failure) => run_report_notice(n, SubAgentConclusion::Failed, &failure.report()),
            }),
        }
    }
}

/// Held by the tool call that waits for a run. A call that is dropped
/// before it settled the run cancels it, which also reaches a turn the
/// host drives on the child, and leaves the run marked for the host to
/// close.
pub(crate) struct CallGuard(Option<Arc<Run>>);

impl CallGuard {
    pub(crate) fn new(run: Arc<Run>) -> Self {
        Self(Some(run))
    }

    pub(crate) fn settled(&mut self) {
        self.0 = None;
    }
}

impl Drop for CallGuard {
    fn drop(&mut self) {
        if let Some(run) = &self.0 {
            run.cancel();
            run.abandoned_call.store(true, Ordering::Release);
        }
    }
}

/// A sub-agent number is used once per session and its run ends once, so
/// this names one notification.
fn notice_id(n: usize) -> String {
    format!("agent-{n}-run-end")
}

/// What the parent of background sub-agent `n` is told when the task that
/// ran it ended with `status`. `outcome` is the report as the model reads
/// it, or what became of a run that has none.
fn task_notice(
    n: usize,
    events: &TaskEventSink,
    kind: TaskKind,
    status: TaskStatus,
    outcome: &str,
) -> AgentMessage {
    let task_id = events.task_id();
    let label = events.label();
    let mut notice = TaskNotice {
        owner: events.owner(),
        task_id,
        kind,
        label: label.to_owned(),
        status,
        body: format!("Background task #{task_id} finished: {label} — {outcome}"),
    }
    .to_message();
    notice.set_id(notice_id(n));
    notice
}

/// What the parent of sub-agent `n` is told of a run that no task and no
/// tool call reports for, because the host that started it is gone.
pub fn run_report_notice(n: usize, conclusion: SubAgentConclusion, report: &str) -> AgentMessage {
    let outcome = match conclusion {
        SubAgentConclusion::Failed => TaskOutcome::Failed { code: None },
        SubAgentConclusion::Completed | SubAgentConclusion::Truncated => TaskOutcome::Succeeded,
    };
    let report = crate::delivered_report(conclusion, report);
    host_notice(n, outcome, format!("Sub-agent {n} finished: {report}"))
}

/// What the parent of background sub-agent `n` is told when the run's host
/// ended before the run did and the user has not continued it.
pub fn interrupted_run_notice(n: usize) -> AgentMessage {
    host_notice(
        n,
        TaskOutcome::Failed { code: None },
        format!(
            "Background agent {n} was interrupted before it finished: the session ended \
             while it ran. It keeps its history, and the user can continue it by sending \
             it a message."
        ),
    )
}

fn host_notice(n: usize, outcome: TaskOutcome, body: String) -> AgentMessage {
    let mut notice = AgentMessage::task_notification(TaskNotification::new(
        format!("agent {n}"),
        TaskNotificationKind::Agent,
        outcome,
        body,
    ));
    notice.set_id(notice_id(n));
    notice
}
