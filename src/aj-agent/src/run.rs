//! The notification the end of a sub-agent's run hands its parent.
//!
//! A run ends once, and at most one notification says so. Who builds it
//! depends on who is left to: the run's task while its host lives, or a
//! host that found the run after its task was lost. All of them give it
//! the same id, so the store holds one whoever came first.

use crate::events::SubAgentConclusion;
use crate::message::{AgentMessage, TaskNotification, TaskNotificationKind, TaskOutcome};
use crate::tool::{TaskEventSink, TaskKind, TaskNotice, TaskStatus};

/// A sub-agent number is used once per session and its run ends once, so
/// this names one notification.
fn notice_id(n: usize) -> String {
    format!("agent-{n}-run-end")
}

/// What the parent of background sub-agent `n` is told when the task that
/// ran it ended with `status`. `outcome` is the report as the model reads
/// it, or what became of a run that has none.
pub(crate) fn task_notice(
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
