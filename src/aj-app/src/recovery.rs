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
use aj_models::types::{Message, ToolResultMessage, UserMessage};
use aj_session::{
    LogEntryKind, LogSnapshot, SessionError, SessionLog, SessionSettings, TaskRecord, TurnState,
    unanswered_spawns, unanswered_tool_calls,
};
use aj_tools::tools::bash::{
    DetachedProcess, SavedBashTask, ended_background_bash, still_running_outcome,
};
use anyhow::Result;

/// The thread-bound operations recovery needs. Recovery never selects a
/// different branch, and every write goes back to the owner it read.
pub trait RecoveryLog {
    fn append(
        &mut self,
        agent: AgentId,
        entry: LogEntryKind,
    ) -> Result<aj_session::EntryRef, SessionError>;
    fn branch(&self, agent: AgentId) -> Result<LogSnapshot, SessionError>;
    fn state(&self) -> Result<LogSnapshot, SessionError>;
    fn goal_usage(&self) -> Result<aj_session::GoalUsage, SessionError>;
    fn sub_agents_with_work(&self) -> Result<Vec<aj_session::LeftSubAgent>, SessionError>;
    fn owns_sub_agent(&self, n: usize) -> bool;
    fn restore_tasks(&self, agent: AgentId) -> Result<Vec<TaskRecord>, SessionError>;
    fn finish_task(
        &self,
        id: usize,
        owner: AgentId,
        notification: &AgentMessage,
    ) -> Result<(), SessionError>;
    fn turn(&self, agent: AgentId) -> TurnState;
    fn waiting(&self, agent: AgentId) -> aj_agent::queue::WaitingList;
    fn pick_up_turn(&mut self, n: usize) -> Result<TurnState, SessionError>;
    fn append_subagent_end(
        &mut self,
        n: usize,
        conclusion: SubAgentConclusion,
        report: &str,
        notification: Option<&AgentMessage>,
    ) -> Result<Option<aj_session::EntryRef>, SessionError>;
}

impl RecoveryLog for SessionLog {
    fn append(
        &mut self,
        agent: AgentId,
        entry: LogEntryKind,
    ) -> Result<aj_session::EntryRef, SessionError> {
        SessionLog::append(self, agent, entry)
    }
    fn branch(&self, agent: AgentId) -> Result<LogSnapshot, SessionError> {
        SessionLog::branch(self, agent)
    }
    fn state(&self) -> Result<LogSnapshot, SessionError> {
        SessionLog::state(self)
    }
    fn goal_usage(&self) -> Result<aj_session::GoalUsage, SessionError> {
        SessionLog::goal_usage(self)
    }
    fn sub_agents_with_work(&self) -> Result<Vec<aj_session::LeftSubAgent>, SessionError> {
        SessionLog::sub_agents_with_work(self)
    }
    fn owns_sub_agent(&self, n: usize) -> bool {
        SessionLog::owns_sub_agent(self, n)
    }
    fn restore_tasks(&self, agent: AgentId) -> Result<Vec<TaskRecord>, SessionError> {
        SessionLog::restore_tasks(self, agent)
    }
    fn finish_task(
        &self,
        id: usize,
        owner: AgentId,
        notification: &AgentMessage,
    ) -> Result<(), SessionError> {
        SessionLog::finish_task(self, id, owner, notification)
    }
    fn turn(&self, agent: AgentId) -> TurnState {
        SessionLog::turn(self, agent)
    }
    fn waiting(&self, agent: AgentId) -> aj_agent::queue::WaitingList {
        SessionLog::waiting(self, agent)
    }
    fn pick_up_turn(&mut self, n: usize) -> Result<TurnState, SessionError> {
        SessionLog::pick_up_turn(self, n)
    }
    fn append_subagent_end(
        &mut self,
        n: usize,
        conclusion: SubAgentConclusion,
        report: &str,
        notification: Option<&AgentMessage>,
    ) -> Result<Option<aj_session::EntryRef>, SessionError> {
        SessionLog::append_subagent_end(self, n, conclusion, report, notification)
    }
}

impl RecoveryLog for aj_session::log::ThreadLog<'_> {
    fn append(
        &mut self,
        agent: AgentId,
        entry: LogEntryKind,
    ) -> Result<aj_session::EntryRef, SessionError> {
        aj_session::log::ThreadLog::append(self, agent, entry)
    }
    fn branch(&self, agent: AgentId) -> Result<LogSnapshot, SessionError> {
        aj_session::log::ThreadLog::branch(self, agent)
    }
    fn state(&self) -> Result<LogSnapshot, SessionError> {
        aj_session::log::ThreadLog::state(self)
    }
    fn goal_usage(&self) -> Result<aj_session::GoalUsage, SessionError> {
        aj_session::log::ThreadLog::goal_usage(self)
    }
    fn sub_agents_with_work(&self) -> Result<Vec<aj_session::LeftSubAgent>, SessionError> {
        aj_session::log::ThreadLog::sub_agents_with_work(self)
    }
    fn owns_sub_agent(&self, n: usize) -> bool {
        aj_session::log::ThreadLog::owns_sub_agent(self, n)
    }
    fn restore_tasks(&self, agent: AgentId) -> Result<Vec<TaskRecord>, SessionError> {
        aj_session::log::ThreadLog::restore_tasks(self, agent)
    }
    fn finish_task(
        &self,
        id: usize,
        owner: AgentId,
        notification: &AgentMessage,
    ) -> Result<(), SessionError> {
        aj_session::log::ThreadLog::finish_task(self, id, owner, notification)
    }
    fn turn(&self, agent: AgentId) -> TurnState {
        aj_session::log::ThreadLog::turn(self, agent)
    }
    fn waiting(&self, agent: AgentId) -> aj_agent::queue::WaitingList {
        aj_session::log::ThreadLog::waiting(self, agent)
    }
    fn pick_up_turn(&mut self, n: usize) -> Result<TurnState, SessionError> {
        aj_session::log::ThreadLog::pick_up_turn(self, n)
    }
    fn append_subagent_end(
        &mut self,
        n: usize,
        conclusion: SubAgentConclusion,
        report: &str,
        notification: Option<&AgentMessage>,
    ) -> Result<Option<aj_session::EntryRef>, SessionError> {
        aj_session::log::ThreadLog::append_subagent_end(self, n, conclusion, report, notification)
    }
}

fn answer_tool_call(
    log: &mut impl RecoveryLog,
    agent: AgentId,
    result: ToolResultMessage,
) -> Result<(), SessionError> {
    log.append(
        agent,
        LogEntryKind::Message {
            message: AgentMessage::wire(Message::ToolResult(result)),
        },
    )?;
    Ok(())
}

fn repair_interrupted_tool_uses(
    log: &mut impl RecoveryLog,
    agent: AgentId,
    branch: &aj_session::ThreadHistory,
) -> Result<bool, SessionError> {
    let dangling = unanswered_tool_calls(branch);
    let changed = !dangling.is_empty();
    for (id, name) in dangling {
        answer_tool_call(
            log,
            agent,
            ToolResultMessage::text(
                id,
                name,
                "Previous session was interrupted before this tool call completed.",
                true,
            ),
        )?;
    }
    Ok(changed)
}

/// What a user is told about an interrupted turn that waits for them.
pub const TURN_INTERRUPTED_NOTICE: &str = "The last turn did not finish. Run \"continue\" \
     from the command palette to resume it.";

/// How the end record of a run that was cut short reports it. A user reads
/// it on the sub-agent's box, and a parent may be handed it as the run's
/// report, so it says who can continue the run.
const INTERRUPTED_RUN: &str = "sub-agent interrupted: its run was cut short before it reported. \
     The user can continue it by sending it a message.";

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
    /// Agents whose turns the last host left unfinished. Their working
    /// marks remain stored, so repeated opens preserve the same Continue set.
    /// A stopped agent is not in this set, even if its assignment is pending.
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
    pub inherit_context: bool,
    /// Provider, API and model of the frozen parent endpoint, when still in context.
    pub parent_model: Option<(String, String, String)>,
    /// A run still owes its parent one report. No process-local caller survives.
    pub(crate) pending_run: Option<PendingRun>,
}

#[derive(Clone, Debug)]
pub(crate) struct PendingRun {
    pub background: bool,
    pub task: String,
}

/// The run `branch` leaves open, for a sub-agent whose turn is `turn`: one
/// without an end record whose agent is not idle.
///
/// A run ends in the commit that ends its last turn, so an idle agent has
/// no open run. Hosts before that rule left runs without an end record,
/// all of them idle, and those are over.
pub(crate) fn pending_run(
    branch: &aj_session::ThreadHistory,
    turn: TurnState,
) -> Option<PendingRun> {
    let ended = branch
        .entries()
        .iter()
        .any(|entry| matches!(entry.entry, LogEntryKind::SubAgentEnd { .. }));
    if ended || turn == TurnState::Idle {
        return None;
    }
    branch
        .entries()
        .iter()
        .find_map(|entry| match &entry.entry {
            LogEntryKind::SubAgentSpawn {
                background, task, ..
            } => Some(PendingRun {
                background: *background,
                task: task.clone(),
            }),
            _ => None,
        })
}

/// Settle the session `log` was just opened on and say what a live
/// session of it holds. A session that is not stored, or holds nothing
/// yet, settles to an empty result.
///
/// The steps, in order. Each is safe to repeat and to stop after:
///
/// 1. A goal that was being pursued is paused.
/// 2. The main agent's tool calls without a result are answered
///    (`docs/principles.md`, "Only the user restarts work").
/// 3. Unfinished sub-agent runs are preserved and their open calls answered.
/// 4. Each task record that ended unwatched has its notification saved and
///    its record removed, in one transaction.
/// 5. Everything is read back: transcripts and the commands still
///    running.
///
/// The goal is read from the branch's state entries. The main agent's
/// branch is then read from the store once: its model context and the
/// state entries before it. A step that appends an answer
/// reads it again, which only a session its host abandoned mid-turn needs.
/// A sub-agent's run is read only when the last host left work for it.
///
/// Step 2 comes before step 3 so a spawning call is repaired before the
/// child's recovered report is queued. A lost call cannot receive a later
/// return, so its outstanding assignment reports by notification instead.
///
/// A sub-agent that cannot be settled does not fail the open. It is left
/// as stored for the next open, and [`Recovered::notices`] names it. An
/// error that means this writer can no longer write the session is
/// returned.
pub fn recover(log: &mut impl RecoveryLog) -> Result<Recovered> {
    let mut recovered = Recovered::default();
    let main = AgentId::Main;

    // The pause is the first write: what the steps below store, an answer
    // to an interrupted call for example, is stored after the goal's
    // active stretch and is none of its usage.
    recovered.goal = pause_goal(log, goal_of(&log.state()?))?;
    let branch = settle_interrupted_calls(log, main)?;

    let mut skipped = Vec::new();
    let mut left = Vec::new();
    for sub in log.sub_agents_with_work()? {
        let n = sub.agent_id;
        let settled = restore_sub_agent(log, n);
        match settled {
            Ok(turn) => left.push((n, turn)),
            Err(error) => {
                skip_or_fail(n, error.into())?;
                skipped.push(n);
            }
        }
    }

    settle_tasks(log, main, &mut recovered.main);
    recovered.goal_history = has_goal_history(&branch);
    recovered.session_env = branch.session_env().cloned();

    read_agent(&branch, main, &mut recovered.main);
    if log.turn(main) == TurnState::Interrupted {
        recovered.interrupted.push(main);
    }
    for (n, turn) in left {
        let interrupted = turn == TurnState::Interrupted;
        let mut agent = RecoveredAgent::default();
        settle_tasks(log, AgentId::Sub(n), &mut agent);
        let runs = log.branch(AgentId::Sub(n)).map_err(anyhow::Error::from);
        match runs.map(|runs| read_sub_agent(&runs, n, turn, agent)) {
            Ok(Some(sub))
                if interrupted
                    || sub.pending_run.is_some()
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

    recovered.notices = skipped.into_iter().map(skipped_notice).collect();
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
pub fn read_sub_agent_run(
    runs: &LogSnapshot,
    n: usize,
    turn: TurnState,
) -> Option<RecoveredSubAgent> {
    read_sub_agent(runs, n, turn, RecoveredAgent::default())
}

fn read_sub_agent(
    runs: &LogSnapshot,
    n: usize,
    turn: TurnState,
    mut agent: RecoveredAgent,
) -> Option<RecoveredSubAgent> {
    let run = runs.agent_branch(AgentId::Sub(n))?;
    let spawned_by_oracle = run.entries().iter().any(|entry| {
        matches!(&entry.entry,
            LogEntryKind::SubAgentSpawn { tool_name, .. } if tool_name == "oracle")
    });
    let spawn = run
        .entries()
        .iter()
        .find(|entry| matches!(entry.entry, LogEntryKind::SubAgentSpawn { .. }))?;
    let inherit_context = matches!(
        spawn.entry,
        LogEntryKind::SubAgentSpawn {
            inherit_context: true,
            ..
        }
    ) && !spawned_by_oracle;
    let parent_model = inherit_context
        .then(|| runs.linearize(&spawn.id, AgentId::Main))
        .and_then(|parent| {
            parent
                .entries()
                .iter()
                .rev()
                .find_map(|entry| match &entry.entry {
                    LogEntryKind::Message { message } => match message.as_stored_wire() {
                        Some(Message::Assistant(a)) => {
                            Some((a.provider.clone(), a.api.clone(), a.model.clone()))
                        }
                        _ => None,
                    },
                    _ => None,
                })
        });
    agent.transcript = runs
        .model_branch(AgentId::Sub(n))
        .expect("owned run exists")
        .agent_messages();
    agent.code_mode_store = run.code_mode_store();
    agent.settings = run.settings();
    agent.usage = runs.usage_reported(AgentId::Sub(n));
    Some(RecoveredSubAgent {
        agent,
        spawned_by_oracle,
        inherit_context,
        parent_model,
        pending_run: pending_run(&run, turn),
    })
}

/// Read `agent`'s context into `into`, from a read of what it continues
/// from (see [`SessionLog::branch_read`]).
fn read_agent(read: &LogSnapshot, agent: AgentId, into: &mut RecoveredAgent) {
    if let Some(branch) = read.agent_branch(agent) {
        into.transcript = read
            .model_branch(agent)
            .expect("owned branch exists")
            .agent_messages();
        into.code_mode_store = branch.code_mode_store();
        into.settings = branch.settings();
        into.usage = read.usage_reported(agent);
    }
}

/// The goal at the head of `branch`.
pub(crate) fn goal_of(branch: &LogSnapshot) -> Option<aj_session::GoalRecord> {
    branch.head().and_then(|head| branch.goal_at(head))
}

/// Look at `agent`'s task records. One that ended while nothing
/// watched it, or was lost, has its notification saved and its record removed.
/// One still running goes to `into` for a live session to watch.
///
/// A command whose end cannot be saved stays recorded for the next open,
/// and so does every command after a failed read.
fn settle_tasks(log: &impl RecoveryLog, agent: AgentId, into: &mut RecoveredAgent) {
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

/// `goal`, the goal of the selected branch as its last record holds it,
/// paused when the last host was pursuing it: opening a session is not
/// authorization to go on with its goal. Terminal and blocked states keep
/// their explanation. Its usage is what the log sums for it
/// ([`SessionLog::goal_usage`]), which no record holds.
pub(crate) fn pause_goal(
    log: &mut impl RecoveryLog,
    goal: Option<aj_session::GoalRecord>,
) -> Result<Option<Goal>, SessionError> {
    let Some(mut goal) = goal else {
        return Ok(None);
    };
    if goal.status == GoalStatus::Active {
        goal.status = GoalStatus::Paused;
        log.append(
            AgentId::Main,
            LogEntryKind::GoalChange {
                goal: Some(goal.clone()),
            },
        )?;
    }
    Ok(Some(goal.with_usage(log.goal_usage()?)))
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
/// record names it, is told the assignment remains outstanding, or is given
/// the report of a run that ended without the call receiving it. Every other call gets the generic result of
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
pub(crate) fn settle_interrupted_calls(
    log: &mut impl RecoveryLog,
    agent: AgentId,
) -> Result<LogSnapshot, SessionError> {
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
            .map_err(|error| SessionError::InvalidAppend(error.to_string()))?;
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
    fn answered(
        log: &impl RecoveryLog,
        agent: AgentId,
    ) -> Result<(aj_session::ThreadHistory, LogSnapshot), SessionError> {
        let read = log.branch(agent)?;
        let branch = read.agent_branch(agent);
        Ok((branch.expect("answering keeps the branch"), read))
    }
    let (branch, read) = answered(log, agent)?;
    for (call, tool, sub_agent) in unanswered_spawns(&read, &branch) {
        if !log.owns_sub_agent(sub_agent) {
            answer_tool_call(
                log,
                agent,
                ToolResultMessage::text(
                    call,
                    tool,
                    "This delegation belongs to another branch. Its work and report were not inherited by this fork.",
                    true,
                ),
            )?;
            continue;
        }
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
                    "Sub-agent {sub_agent}'s assignment remains outstanding on its originating branch. \
                     Session Continue there resumes its unfinished turn and receives its final report \
                     as a notification. A fork inherits neither the work nor its report. \
                     Do not delegate this task again on its owning branch."
                ),
                false,
            ),
        };
        let result = ToolResultMessage::text(call, tool, text, is_error);
        answer_tool_call(log, agent, result)?;
    }
    let (branch, _) = answered(log, agent)?;
    repair_interrupted_tool_uses(log, agent, &branch)?;
    log.branch(agent)
}

/// How sub-agent `n`'s run on the selected branch ended, if it has its end
/// record. A run that cannot be read is taken for one that has none.
fn sub_agent_end(log: &impl RecoveryLog, n: usize) -> Option<(SubAgentConclusion, String)> {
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

pub(crate) fn skipped_notice(n: usize) -> String {
    format!("Sub-agent {n} could not be restored. Its unfinished work was not resumed.")
}

/// Decide what an error while settling sub-agent `n` means. A session is
/// usable without one sub-agent, so the error is logged and the caller
/// skips the sub-agent. An error that says this writer cannot write the
/// session any more is returned, and fails the open.
pub(crate) fn skip_or_fail(n: usize, error: anyhow::Error) -> Result<()> {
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

/// Fail a restored run and queue its report in the same commit. The end
/// record is the durable once-only guard, including a reopen before
/// delivery: a run that has ended is left as it is.
pub(crate) fn fail_restored_run(
    log: &mut impl RecoveryLog,
    n: usize,
    failure: &str,
) -> Result<(), SessionError> {
    let turn = log.turn(AgentId::Sub(n));
    let read = log.branch(AgentId::Sub(n))?;
    let pending = read
        .agent_branch(AgentId::Sub(n))
        .is_some_and(|run| pending_run(&run, turn).is_some());
    if pending {
        let notice = aj_agent::run_report_notice(n, SubAgentConclusion::Failed, failure);
        log.append_subagent_end(n, SubAgentConclusion::Failed, failure, Some(&notice))?;
    }
    Ok(())
}

/// Pick up an abandoned turn without ending its assignment.
pub(crate) fn restore_sub_agent(
    log: &mut impl RecoveryLog,
    n: usize,
) -> Result<TurnState, SessionError> {
    if !log.owns_sub_agent(n) {
        return Ok(TurnState::Idle);
    }
    let read = log.branch(AgentId::Sub(n))?;
    let Some(run) = read.agent_branch(AgentId::Sub(n)) else {
        return Ok(TurnState::Idle);
    };
    let turn = log.pick_up_turn(n)?;
    if let Some(pending) = pending_run(&run, turn) {
        let messages = run.agent_messages();
        if pending.background && turn == TurnState::Stopped {
            fail_restored_run(log, n, "sub-agent cancelled by user")?;
            return Ok(TurnState::Stopped);
        }
        // A spawn is durable before the initial prompt. Restore the original
        // assignment, not a context-free Continue, if the host ended in between.
        if messages.is_empty() && turn != TurnState::Stopped {
            log.append(
                AgentId::Sub(n),
                LogEntryKind::Message {
                    message: AgentMessage::wire(Message::User(UserMessage::text(pending.task))),
                },
            )?;
        }
    }
    // A user-stopped turn was settled by cancellation already. Do not write
    // recovery input that would turn its durable stopped mark into working.
    if turn != TurnState::Stopped {
        settle_interrupted_calls(log, AgentId::Sub(n))?;
    }
    Ok(turn)
}

/// [`close_abandoned_run`] as one write of a live session, for the
/// host that finds a run of its own that nothing will end.
///
/// An error of the store is the write's own error.
pub(crate) async fn close_working_run(journal: &aj_session::Journal, n: usize) -> Result<()> {
    let mut failed = None;
    let recorded = journal.record(|log| {
        let settled = close_abandoned_run(log, n).map(drop);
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

/// Close a live run whose caller was dropped, answering its open calls
/// before committing its failed end. Shutdown uses restoration instead:
/// losing the host must not manufacture a terminal report.
pub(crate) fn close_abandoned_run(log: &mut impl RecoveryLog, n: usize) -> Result<TurnState> {
    let Some(run) = log.branch(AgentId::Sub(n))?.agent_branch(AgentId::Sub(n)) else {
        return Ok(TurnState::Idle);
    };
    let ended =
        |entry: &aj_session::LogEntry| matches!(entry.entry, LogEntryKind::SubAgentEnd { .. });
    if run.entries().iter().any(ended) {
        let turn = log.pick_up_turn(n)?;
        settle_interrupted_calls(log, AgentId::Sub(n))?;
        return Ok(turn);
    }
    let background = run.entries().iter().any(|entry| {
        matches!(
            entry.entry,
            LogEntryKind::SubAgentSpawn {
                background: true,
                ..
            }
        )
    });
    let notification = background.then(|| aj_agent::interrupted_run_notice(n));
    settle_interrupted_calls(log, AgentId::Sub(n))?;
    log.append_subagent_end(
        n,
        SubAgentConclusion::Failed,
        INTERRUPTED_RUN,
        notification.as_ref(),
    )?;

    Ok(TurnState::Stopped)
}

#[cfg(test)]
mod branch_tests {
    use super::*;
    use aj_agent::message::AgentMessage;
    use aj_models::types::{AssistantContent, AssistantMessage, StopReason, ToolCall};

    #[test]
    fn recovering_a_fork_does_not_repair_or_stop_its_live_source() {
        let scratch = tempfile::TempDir::new().unwrap();
        let store = aj_session::ProjectSessions::new(scratch.path().join("sessions"));
        let mut log = SessionLog::create(&store).unwrap();
        log.set_system_prompt("test".into()).unwrap();
        log.append(
            AgentId::Main,
            LogEntryKind::Message {
                message: AgentMessage::wire(Message::User(UserMessage::text("original"))),
            },
        )
        .unwrap();
        log.append(
            AgentId::Main,
            LogEntryKind::Message {
                message: AgentMessage::wire(Message::Assistant(AssistantMessage {
                    content: vec![AssistantContent::ToolCall(ToolCall {
                        id: "live-call".into(),
                        name: "bash".into(),
                        arguments: serde_json::json!({"command": "true"}),
                        is_raw: false,
                    })],
                    stop_reason: StopReason::ToolUse,
                    api: "test".into(),
                    provider: "test".into(),
                    model: "test".into(),
                    account: None,
                    response_id: None,
                    usage: Default::default(),
                    error: None,
                    timestamp: 0,
                })),
            },
        )
        .unwrap();
        let original = log.current_branch_id().unwrap();
        let tip = log.head().cloned().unwrap();
        assert_eq!(log.turn(AgentId::Main), TurnState::Working);
        let fork = log
            .fork_branch(
                &tip,
                vec![LogEntryKind::Message {
                    message: AgentMessage::wire(Message::User(UserMessage::text("alternative"))),
                }],
                None,
            )
            .unwrap();
        let recovered = recover(&mut log.bind_branch(fork).unwrap()).unwrap();
        assert!(recovered.main.transcript.iter().any(|message| {
            matches!(message.as_stored_wire(), Some(Message::ToolResult(result))
                if result.tool_call_id == "live-call" && result.is_error)
        }));
        let source = log.bind_branch(original).unwrap();
        assert_eq!(source.head(), Some(&tip));
        assert_eq!(source.turn(AgentId::Main), TurnState::Working);
        let read = source.branch(AgentId::Main).unwrap();
        let branch = read.agent_branch(AgentId::Main).unwrap();
        assert_eq!(
            unanswered_tool_calls(&branch),
            vec![("live-call".into(), "bash".into())]
        );
        assert!(!branch.agent_messages().iter().any(|message| {
            matches!(message.as_stored_wire(), Some(Message::User(user))
                if serde_json::to_string(user).unwrap().contains("alternative"))
        }));
    }
}
