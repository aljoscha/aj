//! Recovery: what an open does with what the last host left.
//!
//! Every exit of a host is a crash as far as the store can tell, so this
//! is the one path by which a session comes back. [`recover`] reads the
//! stored session, writes what settles it, and returns plain data that
//! says what a live session holds. A host installs that data
//! ([`crate::session::SessionCore`]). What waits for an agent, pending
//! input and task notifications, is not part of it: the log read it when
//! it was opened, and an agent takes it from the session's store.
//!
//! Each settling write is idempotent, and each leaves state the next recovery
//! finishes from. A host that dies inside [`recover`], or after it and
//! before anything was installed, leaves a session the next open recovers
//! to the same result.
//!
//! An interrupted turn is not continued here or by the host. [`recover`]
//! reports those turns, and they wait for the user's `continue`.

use std::collections::BTreeMap;

use aj_agent::events::{AgentId, SubAgentConclusion};
use aj_agent::goal::{Goal, GoalStatus};
use aj_agent::message::AgentMessage;
use aj_agent::queue::Waiting;
use aj_models::types::ToolResultMessage;
use aj_session::{
    LogEntryKind, LogSnapshot, SessionError, SessionLog, SessionSettings, TaskRecord, TurnState,
    answer_tool_call, repair_interrupted_tool_uses, unanswered_spawns, unanswered_tool_calls,
};
use aj_tools::tools::bash::{
    DetachedProcess, SavedBashTask, ended_background_bash, still_running_outcome,
};
use anyhow::Result;

/// What a user is told about an interrupted turn that waits for them.
pub const TURN_INTERRUPTED_NOTICE: &str = "The last turn did not finish. Run \"continue\" \
     from the command palette to resume it. A tool call that was cut off is not run again: \
     the model is told it was interrupted.";

/// How the end record of a run that was cut short reports it. A user reads
/// it on the sub-agent's box, and a parent may be handed it as the run's
/// report, so it says who can continue the run.
const INTERRUPTED_RUN: &str = "sub-agent interrupted: its run was cut short before it reported. \
     The user can continue it by sending it a message.";

/// How the end record reports a background run that saved its completion
/// notification and whose host ended before the record was appended.
const FINISHED_RUN: &str = "sub-agent finished: the session ended before its end was recorded. \
     Its report was delivered to its parent.";

/// A settled session, as [`recover`] returns it.
#[derive(Debug, Default)]
pub struct Recovered {
    /// The main agent, on the thread the open landed on.
    pub main: RecoveredAgent,
    /// The sub-agents of that branch the last host left work for: pending
    /// input, an undelivered notification, a running task or an interrupted
    /// turn. A live session builds each at once. Every other sub-agent is built when it is
    /// first used.
    pub sub_agents: BTreeMap<usize, RecoveredSubAgent>,
    /// The branch's goal. A goal the last host was pursuing is paused.
    pub goal: Option<Goal>,
    /// The branch's environment, `None` when none was recorded.
    pub session_env: Option<BTreeMap<String, String>>,
    /// Whether the session ever recorded a goal.
    pub goal_history: bool,
    /// The highest task id the session minted.
    pub last_task_id: usize,
    /// The agents whose turn the last host left unfinished and that wait
    /// for the user's `continue`: the main agent, and a sub-agent that was
    /// in a turn after its run. Their turns stay stored as working, which
    /// is what the next open reads this from. A sub-agent's run that was
    /// cut short is not among them. The open closed it and told its parent
    /// once that the user can continue it by sending the sub-agent a message.
    pub interrupted: Vec<AgentId>,
    /// What the user is told once, by the first client of this open.
    pub notices: Vec<String>,
}

/// One agent of a settled session.
#[derive(Debug, Default)]
pub struct RecoveredAgent {
    /// The agent's model context.
    pub transcript: Vec<AgentMessage>,
    /// The Code Mode values its thread committed.
    pub code_mode_store: BTreeMap<String, serde_json::Value>,
    /// The settings its thread recorded.
    pub settings: SessionSettings,
    /// What its operations reported as usage, in total.
    pub usage: aj_models::types::Usage,
    /// Task records whose commands were still running when they were looked
    /// at. A live session watches them.
    pub tasks: Vec<TaskRecord>,
}

/// A sub-agent of a settled session.
#[derive(Debug)]
pub struct RecoveredSubAgent {
    pub agent: RecoveredAgent,
    /// The tool that spawned it, which decides its tools and model.
    pub spawned_by_oracle: bool,
}

/// Settle the session `log` was just opened on and say what a live
/// session of it holds. A session that is not stored, or holds nothing
/// yet, settles to an empty result.
///
/// The steps, in order. Each is safe to repeat and to stop after:
///
/// 1. The main agent's tool calls without a result are answered
///    (`docs/principles.md`, "Only the user restarts work").
/// 2. Each sub-agent run left with its turn working is closed, and each
///    sub-agent the last host left work for has its open calls answered.
/// 3. Each task record that ended unwatched has its notification saved and
///    its record removed, in one transaction.
/// 4. A goal that was being pursued is paused.
/// 5. Everything is read back: transcripts and the commands still
///    running.
///
/// The main agent's branch is read from the store once: its model
/// context and the state entries before it. A step that appends an answer
/// reads it again, which only a session its host abandoned mid-turn needs.
/// A sub-agent's run is read only when the last host left work for it.
///
/// Step 1 comes before step 2 so that an `agent` call is answered as
/// interrupted, not with the end record step 2 appends.
///
/// A sub-agent that cannot be settled does not fail the open. It is left
/// as stored for the next open, and [`Recovered::notices`] names it. An
/// error that means this writer can no longer write the session is
/// returned.
pub fn recover(log: &mut SessionLog) -> Result<Recovered> {
    let mut recovered = Recovered::default();
    let main = AgentId::Main;

    let branch = settle_interrupted_calls(log, main)?;

    let mut skipped = Vec::new();
    let mut left = Vec::new();
    for sub in log.sub_agents_with_work()? {
        let n = sub.agent_id;
        let settled = if sub.working {
            settle_working_sub_agent(log, n)
        } else {
            // Its turn is read so that a stopped sub-agent is known as
            // one: the task or the input that makes it one with work
            // must not start a turn for it.
            let turn = log.pick_up_turn(n).map_err(anyhow::Error::from);
            turn.and_then(|turn| settle_interrupted_calls(log, AgentId::Sub(n)).map(|_| turn))
        };
        match settled {
            Ok(turn) => left.push((n, turn == TurnState::Interrupted)),
            Err(error) => {
                skip_or_fail(n, error)?;
                skipped.push(n);
            }
        }
    }

    settle_tasks(log, main, &mut recovered.main);
    recovered.goal_history = has_goal_history(&branch);
    recovered.goal = pause_goal(log, goal_of(&branch))?;
    recovered.session_env = branch.session_env().cloned();

    read_agent(&branch, main, &mut recovered.main);
    if log.turn(main) == TurnState::Interrupted {
        recovered.interrupted.push(main);
    }
    for (n, interrupted) in left {
        let mut agent = RecoveredAgent::default();
        settle_tasks(log, AgentId::Sub(n), &mut agent);
        let runs = log.branch(AgentId::Sub(n)).map_err(anyhow::Error::from);
        match runs.map(|runs| read_sub_agent(&runs, n, agent)) {
            Ok(Some(sub))
                if interrupted
                    || !sub.agent.tasks.is_empty()
                    || !log.waiting(AgentId::Sub(n)).is_empty() =>
            {
                recovered.sub_agents.insert(n, sub);
                if interrupted {
                    recovered.interrupted.push(AgentId::Sub(n));
                }
            }
            Ok(_) => {}
            Err(error) => {
                skip_or_fail(n, error)?;
                skipped.push(n);
            }
        }
    }

    recovered.last_task_id = log.last_task_id()?;
    recovered.notices = skipped
        .into_iter()
        .map(|n| {
            format!(
                "Sub-agent {n} could not be restored when this session was opened, so its \
                 interrupted or pending work was not picked up. The rest of the session is \
                 unaffected."
            )
        })
        .collect();
    let waiting = recovered
        .interrupted
        .iter()
        .filter_map(|agent| match agent {
            AgentId::Sub(n) => Some(format!(
                "Sub-agent {n}'s last turn did not finish. Run \"continue\" from the command \
                 palette to resume it, or send it a message."
            )),
            // A client shows the main agent's from the session's state.
            AgentId::Main => None,
        });
    recovered.notices.extend(waiting);
    Ok(recovered)
}

/// Sub-agent `n`'s run on the selected branch as a live session builds
/// an agent from it, from `runs`, a read of its runs there (see
/// [`SessionLog::branch_read`]). `None` when the branch shows no run of
/// it.
pub fn read_sub_agent_run(runs: &LogSnapshot, n: usize) -> Option<RecoveredSubAgent> {
    read_sub_agent(runs, n, RecoveredAgent::default())
}

fn read_sub_agent(
    runs: &LogSnapshot,
    n: usize,
    mut agent: RecoveredAgent,
) -> Option<RecoveredSubAgent> {
    let run = runs.agent_branch(AgentId::Sub(n))?;
    let spawned_by_oracle = run.entries().iter().any(|entry| {
        matches!(&entry.entry,
            LogEntryKind::SubAgentSpawn { tool_name, .. } if tool_name == "oracle")
    });
    agent.transcript = run.agent_messages();
    agent.code_mode_store = run.code_mode_store();
    agent.settings = run.settings();
    agent.usage = runs.usage_reported(AgentId::Sub(n));
    Some(RecoveredSubAgent {
        agent,
        spawned_by_oracle,
    })
}

/// Read `agent`'s context into `into`, from a read of what it continues
/// from (see [`SessionLog::branch_read`]).
fn read_agent(read: &LogSnapshot, agent: AgentId, into: &mut RecoveredAgent) {
    if let Some(branch) = read.agent_branch(agent) {
        into.transcript = branch.agent_messages();
        into.code_mode_store = branch.code_mode_store();
        into.settings = branch.settings();
        into.usage = read.usage_reported(agent);
    }
}

/// The goal at the head of `branch`.
pub(crate) fn goal_of(branch: &LogSnapshot) -> Option<Goal> {
    branch.head().and_then(|head| branch.goal_at(head))
}

/// Look at `agent`'s task records. One that ended while nothing
/// watched it, or was lost, has its notification saved and its record removed.
/// One still running goes to `into` for a live session to watch.
///
/// A command whose end cannot be saved stays recorded for the next open,
/// and so does every command after a failed read.
fn settle_tasks(log: &SessionLog, agent: AgentId, into: &mut RecoveredAgent) {
    let saved = match log.restore_tasks(agent) {
        Ok(saved) => saved,
        Err(error) => {
            tracing::warn!("could not read {agent:?}'s background tasks: {error}");
            return;
        }
    };
    for task in saved {
        let bash = saved_bash_task(&task);
        let Some(notice) = ended_background_bash(&bash) else {
            into.tasks.push(task);
            continue;
        };
        match log.finish_task(task.id, agent, &notice.to_message()) {
            Ok(()) => bash.process.discard_exit_file(),
            Err(error) => {
                let id = task.id;
                tracing::warn!(
                    task_id = id,
                    "could not save a background task's end: {error}"
                );
            }
        }
    }
}

/// A task record as the bash tool takes it up.
pub(crate) fn saved_bash_task(task: &TaskRecord) -> SavedBashTask {
    SavedBashTask {
        id: task.id,
        owner: task.owner,
        call_id: task.call_id.clone(),
        command: task.command.clone(),
        running_for: (chrono::Utc::now() - task.started_at)
            .to_std()
            .unwrap_or_default(),
        process: DetachedProcess {
            pid: task.pid,
            start_time: task.process_start,
            output_path: task.output_path.clone(),
            exit_path: task.exit_path.clone(),
        },
    }
}

/// `goal`, the goal of the selected branch, paused when the last host
/// was pursuing it: opening a session is not authorization to go on with
/// its goal. Terminal and blocked states keep their explanation.
pub(crate) fn pause_goal(
    log: &mut SessionLog,
    mut goal: Option<Goal>,
) -> Result<Option<Goal>, SessionError> {
    if let Some(goal) = &mut goal
        && goal.status == GoalStatus::Active
    {
        goal.status = GoalStatus::Paused;
        log.append(
            AgentId::Main,
            LogEntryKind::GoalChange {
                goal: Some(goal.clone()),
            },
        )?;
    }
    Ok(goal)
}

/// Whether the branch `read` holds ever recorded a goal. Even a cleared
/// goal needs a model hint that supersedes old continuation instructions,
/// and a branch without goal history needs none.
pub(crate) fn has_goal_history(read: &LogSnapshot) -> bool {
    read.entries_in_order()
        .iter()
        .any(|entry| matches!(entry.entry, LogEntryKind::GoalChange { .. }))
}

/// Answer every tool call `agent`'s last host left without a result on
/// its thread of the selected branch, so the branch is valid
/// input for the model again.
///
/// A bash call that launched a recorded background task is answered with
/// the task's id: the host ended between recording the task and reporting
/// the launch. A call that spawned a sub-agent, as the sub-agent's spawn
/// record names it, is told the sub-agent was interrupted and can be
/// continued, or is given the report of a run that ended without the call
/// receiving it. Every other call gets the generic result of
/// [`repair_interrupted_tool_uses`]. That includes a bash call that waited
/// for its command, which ended with the host, and a Code Mode `exec`
/// whose cell ended with it.
///
/// Every answer is appended for a call that is open, so a host that ends
/// anywhere in here answers no call twice, and the next call of this
/// function answers the rest.
///
/// Returns the read of what `agent` continues from, as it is once the
/// calls are answered. A thread without an open call is read once.
fn settle_interrupted_calls(log: &mut SessionLog, agent: AgentId) -> Result<LogSnapshot> {
    let read = log.branch(agent)?;
    let Some(branch) = read.agent_branch(agent) else {
        return Ok(read);
    };
    let open = unanswered_tool_calls(&branch);
    if open.is_empty() {
        return Ok(read);
    }
    for saved in log.restore_tasks(agent)? {
        if !open
            .iter()
            .any(|(id, tool)| *id == saved.call_id && tool == "bash")
        {
            continue;
        }
        let outcome = still_running_outcome(saved.command, saved.id, saved.output_path)
            .map_err(anyhow::Error::from_boxed)?;
        let result = ToolResultMessage {
            tool_call_id: saved.call_id,
            tool_name: "bash".into(),
            details: serde_json::to_value(&outcome.details).ok(),
            content: outcome.content,
            is_error: outcome.is_error,
            timestamp: 0,
        };
        answer_tool_call(log, agent, result)?;
    }
    let answered = |log: &mut SessionLog| -> Result<_> {
        let read = log.branch(agent)?;
        let branch = read.agent_branch(agent);
        Ok((branch.expect("answering keeps the branch"), read))
    };
    let (branch, read) = answered(log)?;
    for (call, tool, sub_agent) in unanswered_spawns(&read, &branch) {
        let (text, is_error) = match sub_agent_end(log, sub_agent) {
            // The run ended and only its report did not reach the call.
            Some((conclusion, report)) => (
                format!(
                    "Sub-agent {sub_agent} ended its run, and the session ended before this \
                     call received its report. Its report:\n\n{}",
                    aj_agent::delivered_report(conclusion, &report)
                ),
                conclusion != SubAgentConclusion::Completed,
            ),
            None => (
                format!(
                    "Sub-agent {sub_agent} was interrupted before it reported: the session \
                     ended while this call waited for it. It keeps its branch, and the \
                     user can continue it by sending it a message."
                ),
                true,
            ),
        };
        let result = ToolResultMessage::text(call, tool, text, is_error);
        answer_tool_call(log, agent, result)?;
    }
    let (branch, _) = answered(log)?;
    repair_interrupted_tool_uses(log, agent, &branch)?;
    Ok(log.branch(agent)?)
}

/// How sub-agent `n`'s run on the selected branch ended, if it has its end
/// record. A run that cannot be read is taken for one that has none.
fn sub_agent_end(log: &SessionLog, n: usize) -> Option<(SubAgentConclusion, String)> {
    let run = match log.branch(AgentId::Sub(n)) {
        Ok(runs) => runs.agent_branch(AgentId::Sub(n))?,
        Err(error) => {
            tracing::warn!("could not read sub-agent {n}'s run: {error}");
            return None;
        }
    };
    run.entries().iter().find_map(|entry| match &entry.entry {
        LogEntryKind::SubAgentEnd { conclusion, report } => Some((*conclusion, report.clone())),
        _ => None,
    })
}

/// Decide what an error while settling sub-agent `n` means. A session is
/// usable without one sub-agent, so the error is logged and the caller
/// skips the sub-agent. An error that says this writer cannot write the
/// session any more is returned, and fails the open.
fn skip_or_fail(n: usize, error: anyhow::Error) -> Result<()> {
    let fatal = error.chain().any(|cause| {
        cause
            .downcast_ref::<SessionError>()
            .is_some_and(SessionError::ends_the_writer)
    });
    if fatal {
        return Err(error);
    }
    tracing::warn!("sub-agent {n} could not be restored and is skipped: {error:#}");
    Ok(())
}

/// [`settle_working_sub_agent`] as one write of a live session, for the
/// host that finds a run of its own that nothing will end.
///
/// A busy database is waited out as for every write of the journal (see
/// [`aj_session::JournalGuard::record`]): an error of the store is the
/// write's own error, and settling is safe to repeat.
pub(crate) async fn close_working_run(journal: &aj_session::Journal, n: usize) -> Result<()> {
    let mut failed = None;
    let recorded = journal.record(|log| {
        let settled = settle_working_sub_agent(log, n).map(drop);
        match settled.map_err(anyhow::Error::downcast) {
            Ok(()) => Ok(()),
            Err(Ok(error)) => Err(error),
            Err(Err(other)) => {
                failed = Some(other);
                Ok(())
            }
        }
    });
    recorded.await?;
    failed.map_or(Ok(()), Err)
}

/// Settle sub-agent `n`, whose turn is stored as working and runs nowhere:
/// the last host left it, or the tool call that ran it in this host is
/// gone without having ended it (see `Driver::end_unended_turns`).
///
/// A run without an end record was cut short. It gets its one
/// `SubAgentEnd`, which says it was interrupted. A foreground run's parent
/// is told by the answer to its tool call ([`settle_interrupted_calls`]).
/// A background run's parent is told by a notification saved here
/// ([`aj_agent::interrupted_run_notice`]), unless the run saved its own
/// completion under the same id before its host ended. The stored turn is the signal, not the
/// missing end record alone: a run that an older host dropped with its
/// parent's cancelled turn has none either, and was ended by that host.
///
/// A run with an end record needs no closing: the turn left working is a
/// later one, or an earlier open appended the record and ended before it
/// stored the turn's end. Its open tool calls are answered, and its turn
/// is read as the main agent's is: interrupted while the thread
/// leaves input unanswered, which it stays stored as, and idle otherwise.
/// The reading is returned.
///
/// A run closed here has its open tool calls answered and its turn stored
/// as stopped, so later opens do not read it and nothing starts a turn
/// for its agent before it is sent a message.
///
/// Exactly once across opens and a host that ends in between: the notification
/// has one id from the run's start to its delivery, whoever saves it, and
/// a save under that id replaces or is dropped as delivered. The end
/// record is appended after the notification is known to be saved, and the turn
/// is stored as stopped last.
pub(crate) fn settle_working_sub_agent(log: &mut SessionLog, n: usize) -> Result<TurnState> {
    let Some(run) = log.branch(AgentId::Sub(n))?.agent_branch(AgentId::Sub(n)) else {
        return Ok(TurnState::Idle);
    };
    let ended =
        |entry: &aj_session::LogEntry| matches!(entry.entry, LogEntryKind::SubAgentEnd { .. });
    if let Some(end) = run.entries().iter().position(ended) {
        // A later turn starts with a message that is not a tool result.
        // Without one, an earlier open closed the run and ended before it
        // stored the turn's end, and this one finishes that.
        let later_turn = run.entries()[end + 1..].iter().any(|entry| {
            let LogEntryKind::Message { message } = &entry.entry else {
                return false;
            };
            !matches!(
                message.as_stored_wire(),
                Some(aj_models::types::Message::ToolResult(_))
            )
        });
        settle_interrupted_calls(log, AgentId::Sub(n))?;
        if later_turn {
            return Ok(log.pick_up_turn(n)?);
        }
        log.set_turn(AgentId::Sub(n), TurnState::Stopped)?;
        return Ok(TurnState::Stopped);
    }
    {
        let background = run.entries().iter().any(|entry| {
            matches!(
                entry.entry,
                LogEntryKind::SubAgentSpawn {
                    background: true,
                    ..
                }
            )
        });
        let mut report = INTERRUPTED_RUN;
        if background {
            // The run's notification has one id. A pending one under it is
            // the completion the run saved before its host ended, or the
            // notification an earlier open saved here before it ended too.
            let announced = aj_agent::interrupted_run_notice(n);
            let waiting = log.waiting(AgentId::Main);
            let saved = waiting.iter().find_map(|item| match item {
                Waiting::TaskNotification(notice) if notice.id() == announced.id() => {
                    Some(notice.clone())
                }
                _ => None,
            });
            let stored = |notice: &AgentMessage| serde_json::to_value(notice).ok();
            match saved {
                Some(saved) if stored(&saved) != stored(&announced) => report = FINISHED_RUN,
                Some(_) => {}
                // Dropped by the store when the completion was delivered
                // already.
                None => log.save_task_notification(AgentId::Main, &announced)?,
            }
        }
        log.append_subagent_end(n, SubAgentConclusion::Failed, report)?;
    }
    settle_interrupted_calls(log, AgentId::Sub(n))?;
    log.set_turn(AgentId::Sub(n), TurnState::Stopped)?;
    Ok(TurnState::Stopped)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use aj_agent::events::AgentSettings;
    use aj_models::types::{Message, UserMessage};
    use aj_session::{Journal, ProjectSessions, lock_database};

    use super::*;

    /// Closing a run waits out a database another writer holds, as every
    /// write of a live session does, and closes the run once.
    #[tokio::test]
    async fn closing_a_run_waits_out_a_busy_database() {
        let dir = tempfile::TempDir::new().unwrap();
        let sessions = ProjectSessions::new(dir.path().join("sessions"));
        let mut log = SessionLog::create(&sessions).unwrap();
        let asked = AgentMessage::wire(Message::User(UserMessage::text("delegate it")));
        let asked = LogEntryKind::Message { message: asked };
        let at = log.append(AgentId::Main, asked).unwrap().id;
        let settings = AgentSettings {
            context_window: 0,
            provider: "p".into(),
            model_id: "m".into(),
            thinking: "off".into(),
            thinking_display: String::new(),
            speed: "default".into(),
            verbosity: "default".into(),
        };
        let spawned = log.append_subagent_spawn(1, at, "look", "agent", None, false, &settings);
        spawned.unwrap();
        assert_eq!(log.turn(AgentId::Sub(1)), TurnState::Working);

        // Held for several times as long as one try of a write waits, so
        // the first try is refused.
        let other = lock_database(&log);
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            drop(other);
        });
        let journal = Journal::new(Arc::new(tokio::sync::Mutex::new(log)));
        close_working_run(&journal, 1)
            .await
            .expect("the run closes");
        release.join().unwrap();

        assert_eq!(journal.turn(AgentId::Sub(1)), TurnState::Stopped);
        let log = journal.lock().await;
        let run = log.branch(AgentId::Sub(1)).unwrap();
        let run = run.agent_branch(AgentId::Sub(1)).unwrap();
        let ended =
            |entry: &&aj_session::LogEntry| matches!(entry.entry, LogEntryKind::SubAgentEnd { .. });
        assert_eq!(run.entries().iter().filter(ended).count(), 1);
    }
}
