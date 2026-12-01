//! `task_stop` stops background work and reports its final status and output.
//! It uses [`ExecutionMode::Control`] so sequential work cannot block a stop.
//! Session-wide task IDs are authorized through [`may_resolve`].
//!
//! [`ExecutionMode::Control`]: aj_agent::tool::ExecutionMode::Control

use std::time::Duration;

use aj_agent::TaskRegistry;
use aj_agent::events::AgentId;
use aj_agent::tool::{
    BashStreamTruncation, TaskId, TaskKind, TaskStatus, ToolContext, ToolDefinition, ToolDetails,
    ToolOutcome,
};
use aj_models::types::UserContent;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::tools::bash::{render_stream_block, task_status_text};
use crate::truncate::{BASH_MAX_BYTES, BASH_MAX_LINES, TruncatedBy, truncate_tail};

const STOP_DESCRIPTION: &str = r#"
Stop a background task. Kills the task's process group, waits briefly for it
to terminate, and reports the final status and output tail. Stopping an
already-finished task is not an error — it reports the terminal status.
The main agent can stop any session task. Sub-agents can stop only their own.
"#;

/// Bounded grace `task_stop` waits for the driver to flip the status
/// after firing the task's cancel token. Drivers respond promptly
/// (SIGKILL on the process group + reap), so this only guards against
/// a wedged driver; on expiry we report whatever status we see.
const STOP_GRACE: Duration = Duration::from_secs(5);

#[derive(Clone)]
pub struct TaskStopTool;

#[derive(JsonSchema, Deserialize, Clone, Debug)]
pub struct TaskStopInput {
    /// Id of the background task to stop.
    pub id: TaskId,
}

impl ToolDefinition for TaskStopTool {
    type Input = TaskStopInput;

    fn name(&self) -> &'static str {
        "task_stop"
    }

    fn description(&self) -> &'static str {
        STOP_DESCRIPTION
    }

    fn execution_mode(&self) -> aj_agent::tool::ExecutionMode {
        aj_agent::tool::ExecutionMode::Control
    }

    async fn execute(
        &self,
        ctx: &mut dyn ToolContext,
        input: Self::Input,
    ) -> Result<ToolOutcome, aj_agent::BoxError> {
        let registry = ctx.task_registry();
        let caller = ctx.agent_id();
        let status = match resolve(&registry, caller, input.id) {
            Resolved::Allowed(status) => status,
            Resolved::Foreign => return Ok(foreign_id_outcome(&registry, caller, input.id)),
            Resolved::Unknown => return Ok(unknown_id_outcome(&registry, caller, input.id)),
        };
        if !status.is_terminal() {
            registry.kill(input.id);
            let _ = tokio::time::timeout(STOP_GRACE, registry.wait_terminal(input.id)).await;
        }
        Ok(report_outcome(&registry, caller, input.id))
    }
}

/// The main agent may read or stop any task in its session. Sub-agents
/// may act only on their own tasks, not their parent's or siblings'.
fn may_resolve(caller: AgentId, owner: AgentId) -> bool {
    caller == AgentId::Main || caller == owner
}

/// How an id resolves for a given caller.
enum Resolved {
    /// The caller may act on the task, which is in this status.
    Allowed(TaskStatus),
    /// The task exists but another agent owns it.
    Foreign,
    /// No task with this id in the session.
    Unknown,
}

/// Resolve `id` for `caller`, applying [`may_resolve`].
///
/// Task ids are session-wide, so an id names a task regardless of who
/// asks. A caller that may not act on one is told so rather than told
/// the task doesn't exist: ids are handed around between agents, and
/// pretending an id the caller was just given is unknown reads as a
/// bug to model and user alike.
fn resolve(registry: &TaskRegistry, caller: AgentId, id: TaskId) -> Resolved {
    match registry.summary(id) {
        None => Resolved::Unknown,
        Some(summary) if may_resolve(caller, summary.owner) => Resolved::Allowed(summary.status),
        Some(_) => Resolved::Foreign,
    }
}

/// Compose the status + rolling-tail report for task `id`.
///
/// Bash-backed tasks render through the standard bash budgets and
/// markers onto [`ToolDetails::Bash`] (with `task_id` set and
/// `exit_code` populated once terminal); agent-backed tasks render
/// what [`aj_agent::tool::TaskRead`] gives as [`ToolDetails::Text`].
fn report_outcome(registry: &TaskRegistry, caller: AgentId, id: TaskId) -> ToolOutcome {
    let Some(summary) = registry.summary(id) else {
        return unknown_id_outcome(registry, caller, id);
    };
    let Some((status, read)) = registry.read(id) else {
        return unknown_id_outcome(registry, caller, id);
    };

    let header = match status {
        TaskStatus::Running => format!("Background task #{id} still running: {}", summary.label),
        terminal => format!(
            "Background task #{id} finished: {} — {}",
            summary.label,
            task_status_text(terminal)
        ),
    };

    if let TaskKind::CodeMode { cell_id } = &summary.kind {
        let header = if status == TaskStatus::Running {
            format!(
                "Code Mode cell {cell_id} is open (task #{id}). Collect its final result with wait."
            )
        } else {
            header
        };
        let body = read.report.unwrap_or_default();
        return ToolOutcome {
            structured_content: None,
            content: vec![UserContent::text(format!("{header}\n{body}"))],
            details: ToolDetails::Text {
                summary: header,
                body,
            },
            is_error: false,
        };
    }

    if let TaskKind::Agent { agent_id, .. } = &summary.kind {
        // Agent-backed tasks have no process streams to tail. While
        // the run is live the body points at the sub-agent's chat;
        // once terminal the driver has stored the final report on the
        // output source, so a read returns it (the same text the
        // task notification delivers).
        let body = match read.report {
            Some(report) if status.is_terminal() => report,
            _ => format!("Sub-agent {agent_id} runs this task in its own chat."),
        };
        return ToolOutcome {
            structured_content: None,
            content: vec![UserContent::text(format!("{header}\n{body}"))],
            details: ToolDetails::Text {
                summary: header,
                body,
            },
            is_error: false,
        };
    }

    let (stdout_str, stdout_truncation) = truncate_stream_tail(&read.stdout_tail);
    let (stderr_str, stderr_truncation) = truncate_stream_tail(&read.stderr_tail);
    let block = render_stream_block(
        &stdout_str,
        &stderr_str,
        stdout_truncation.as_ref(),
        stderr_truncation.as_ref(),
        read.spill_path.as_deref(),
    );

    let mut wire = header;
    if !block.is_empty() {
        wire.push('\n');
        wire.push_str(&block);
    }
    if let Some(path) = &read.spill_path {
        if !wire.ends_with('\n') {
            wire.push('\n');
        }
        wire.push_str(&format!("Full output: {}", path.display()));
    }

    let exit_code = match status {
        TaskStatus::Exited(code) | TaskStatus::CaptureFailed(code) => code,
        TaskStatus::Running | TaskStatus::Killed => None,
    };
    ToolOutcome {
        structured_content: None,
        content: vec![UserContent::text(wire)],
        details: ToolDetails::Bash {
            command: summary.label,
            stdout: stdout_str,
            stderr: stderr_str,
            exit_code,
            truncated: stdout_truncation.is_some() || stderr_truncation.is_some(),
            full_output_path: read.spill_path,
            stdout_truncation,
            stderr_truncation,
            task_id: Some(id),
        },
        is_error: false,
    }
}

/// Apply the standard bash display budgets to a rolling tail.
///
/// NOTE: the truncation summary counts the rolling tail, not the full
/// stream — the tail is the only window a stateless read has. The
/// exact byte totals and the full output live on the spill file.
#[allow(clippy::as_conversions)]
fn truncate_stream_tail(tail: &str) -> (String, Option<BashStreamTruncation>) {
    let tt = truncate_tail(tail, BASH_MAX_LINES, BASH_MAX_BYTES);
    if !tt.truncated {
        return (tt.content, None);
    }
    let last_line_bytes = tail
        .rsplit('\n')
        .next()
        .map(|l| l.len() as u64)
        .unwrap_or(0);
    let summary = BashStreamTruncation {
        total_lines: tt.total_lines as u64,
        total_bytes: tt.total_bytes as u64,
        output_lines: tt.output_lines as u64,
        output_bytes: tt.output_bytes as u64,
        truncated_by: tt.truncated_by.unwrap_or(TruncatedBy::Bytes),
        last_line_partial: tt.last_line_partial,
        last_line_bytes,
    };
    (tt.content, Some(summary))
}

/// `is_error` outcome for an id that names no task in the session.
fn unknown_id_outcome(registry: &TaskRegistry, caller: AgentId, id: TaskId) -> ToolOutcome {
    error_outcome(
        registry,
        caller,
        id,
        format!("No background task with id {id}."),
        "unknown id",
    )
}

/// `is_error` outcome for a task the caller may not act on.
fn foreign_id_outcome(registry: &TaskRegistry, caller: AgentId, id: TaskId) -> ToolOutcome {
    error_outcome(
        registry,
        caller,
        id,
        format!("Background task #{id} belongs to another agent."),
        "not your task",
    )
}

/// Compose an `is_error` outcome from `reason`, appending `caller`'s
/// own live task ids so the model can correct itself. The listing is
/// caller-scoped because it is there to help the caller, not to keep
/// other agents' tasks secret.
fn error_outcome(
    registry: &TaskRegistry,
    caller: AgentId,
    id: TaskId,
    reason: String,
    summary: &str,
) -> ToolOutcome {
    let live: Vec<String> = registry
        .snapshot()
        .into_iter()
        .filter(|s| s.owner == caller && !s.status.is_terminal())
        .map(|s| format!("#{} ({})", s.id, s.label))
        .collect();
    let live_text = if live.is_empty() {
        "none".to_string()
    } else {
        live.join(", ")
    };
    let body = format!("{reason} Your live tasks: {live_text}");
    ToolOutcome {
        structured_content: None,
        content: vec![UserContent::text(body.clone())],
        details: ToolDetails::Text {
            summary: format!("task #{id}: {summary}"),
            body,
        },
        is_error: true,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use aj_agent::TaskRegistry;
    use aj_agent::tool::TaskId;

    use aj_models::types::UserContent;

    use super::*;
    use crate::testing::DummyToolContext;
    use crate::tools::bash::{BashInput, BashTool};

    fn extract_text(content: &[UserContent]) -> String {
        content
            .iter()
            .filter_map(|c| match c {
                UserContent::Text(t) => Some(t.text.as_str()),
                UserContent::Image(_) => None,
            })
            .collect::<Vec<_>>()
            .join("")
    }

    /// Start `command` as a background bash task on `ctx`, returning
    /// the task id and the guard of the directory that holds its files.
    async fn start_background(
        ctx: &mut DummyToolContext,
        command: &str,
    ) -> (TaskId, tempfile::TempDir) {
        let dir = tempfile::TempDir::new().expect("create temp dir");
        let outcome = BashTool::new(false, Some(dir.path().to_path_buf()))
            .execute(
                ctx,
                BashInput {
                    command: command.to_string(),
                    timeout: 30,
                    description: "test background".to_string(),
                    run_in_background: true,
                },
            )
            .await
            .expect("execute bash");
        match &outcome.details {
            ToolDetails::Bash {
                task_id: Some(id),
                full_output_path: Some(_),
                ..
            } => (*id, dir),
            other => panic!("expected started Bash details, got {other:?}"),
        }
    }

    async fn stop_task(ctx: &mut DummyToolContext, id: TaskId) -> ToolOutcome {
        TaskStopTool
            .execute(ctx, TaskStopInput { id })
            .await
            .expect("task_stop executes")
    }

    /// Poll `cond` until it holds (bounded), yielding to the runtime
    /// so detached drivers and reader tasks make progress.
    async fn wait_for(mut cond: impl FnMut() -> bool, what: &str) {
        for _ in 0..200 {
            if cond() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("timed out waiting for {what}");
    }

    /// Tails larger than the bash budgets pick up the standard
    /// `[Showing lines ...]` markers, with the spill path attached.
    #[tokio::test]
    async fn long_tail_gets_truncation_markers() {
        let mut ctx = DummyToolContext::default();
        // ~200KB of stdout overflows the 50KB display budget; the
        // command exits so the read sees the final tail.
        let (id, _dir) = start_background(&mut ctx, "yes ABCDEFGH | head -c 200000").await;

        tokio::time::timeout(
            Duration::from_secs(10),
            ctx.task_registry().wait_terminal(id),
        )
        .await
        .expect("task terminates")
        .expect("known task");
        let outcome = stop_task(&mut ctx, id).await;
        assert!(!outcome.is_error);
        let wire = extract_text(&outcome.content);
        assert!(wire.contains("[Showing lines "), "wire tail: {wire:?}");
        assert!(wire.contains(" of stdout"), "wire tail: {wire:?}");
        match &outcome.details {
            ToolDetails::Bash {
                truncated: true,
                stdout_truncation: Some(t),
                ..
            } => {
                assert!(t.output_bytes <= 50 * 1024);
            }
            other => panic!("expected truncated Bash details, got {other:?}"),
        }
    }

    /// Unknown ids are an error outcome that lists the live task ids
    /// so the model can correct itself.
    #[tokio::test]
    async fn unknown_id_lists_live_tasks() {
        let mut ctx = DummyToolContext::default();
        let (id, _dir) = start_background(&mut ctx, "sleep 30").await;

        let outcome = stop_task(&mut ctx, 999).await;
        assert!(outcome.is_error);
        let wire = extract_text(&outcome.content);
        assert!(
            wire.contains("No background task with id 999"),
            "wire: {wire:?}"
        );
        assert!(
            wire.contains(&format!("#{id} (sleep 30)")),
            "wire: {wire:?}"
        );
    }

    /// `task_stop` kills the whole process group: a grandchild
    /// spawned by the shell dies with it.
    #[tokio::test]
    async fn task_stop_kills_the_process_group() {
        let mut ctx = DummyToolContext::default();
        // Unique sleep duration so pgrep only matches this test's
        // grandchild even when tests run in parallel.
        let marker = format!("60.{}", std::process::id());
        let command = format!("sleep {marker} & wait");
        let (id, _dir) = start_background(&mut ctx, &command).await;

        let grandchild_alive = || {
            std::process::Command::new("pgrep")
                .args(["-f", &format!("sleep {marker}")])
                .output()
                .map(|out| out.status.success())
                .unwrap_or(false)
        };
        wait_for(grandchild_alive, "grandchild to spawn").await;

        let outcome = TaskStopTool
            .execute(&mut ctx, TaskStopInput { id })
            .await
            .expect("task_stop executes");
        assert!(!outcome.is_error);
        let wire = extract_text(&outcome.content);
        assert!(wire.contains("killed"), "wire: {wire:?}");
        assert_eq!(ctx.task_registry().status(id), Some(TaskStatus::Killed));

        // The process-group SIGKILL reaches the shell's grandchild.
        wait_for(|| !grandchild_alive(), "grandchild to die").await;
    }

    /// Stopping an already-finished task is a normal report of its
    /// terminal status, not an error.
    #[tokio::test]
    async fn task_stop_on_terminal_task_reports_normally() {
        let mut ctx = DummyToolContext::default();
        let (id, _dir) = start_background(&mut ctx, "echo hi").await;
        let registry = ctx.task_registry();
        tokio::time::timeout(Duration::from_secs(10), registry.wait_terminal(id))
            .await
            .expect("task terminates")
            .expect("task id known");

        let outcome = TaskStopTool
            .execute(&mut ctx, TaskStopInput { id })
            .await
            .expect("task_stop executes");
        assert!(!outcome.is_error);
        let wire = extract_text(&outcome.content);
        assert!(wire.contains("exit code 0"), "wire: {wire:?}");
    }

    /// Register a `Running` task owned by `owner`, standing in for a
    /// task the calling agent never started. The cancel token comes
    /// back so a test can tell whether a denied `task_stop` still
    /// reached [`TaskRegistry::kill`]: there is no driver here, so the
    /// status stays `Running` either way.
    fn register_foreign(
        registry: &TaskRegistry,
        owner: AgentId,
        label: &str,
    ) -> (TaskId, tokio_util::sync::CancellationToken) {
        let output: Arc<dyn aj_agent::tool::TaskOutputSource> = Arc::new(StubAgentOutput {
            report: std::sync::Mutex::new(None),
        });
        registry.register_unowned_for_test(
            owner,
            "test-call".to_string(),
            TaskKind::Agent {
                agent_id: 7,
                task: "sibling work".to_string(),
            },
            label.to_string(),
            output,
        )
    }

    /// A denied `task_stop` never reaches the kill: neither for a
    /// sibling's task nor for the parent's.
    #[tokio::test]
    async fn denied_task_stop_does_not_kill() {
        let mut ctx = DummyToolContext::default().with_agent_id(AgentId::Sub(1));
        let registry = ctx.task_registry();
        let (sibling, sibling_cancel) =
            register_foreign(&registry, AgentId::Sub(2), "sibling work");
        let (parent, parent_cancel) = register_foreign(&registry, AgentId::Main, "parent work");

        for (id, cancel) in [(sibling, sibling_cancel), (parent, parent_cancel)] {
            let outcome = TaskStopTool
                .execute(&mut ctx, TaskStopInput { id })
                .await
                .expect("task_stop executes");
            assert!(outcome.is_error);
            let wire = extract_text(&outcome.content);
            assert!(
                wire.contains(&format!("Background task #{id} belongs to another agent")),
                "wire: {wire:?}"
            );
            assert!(
                !cancel.is_cancelled(),
                "task #{id} must not have been cancelled"
            );
            assert_eq!(registry.status(id), Some(TaskStatus::Running));
        }
    }

    /// Ownership scoping doesn't get in the caller's own way: a
    /// sub-agent stops the task it started.
    #[tokio::test]
    async fn owned_task_is_stoppable() {
        let mut ctx = DummyToolContext::default().with_agent_id(AgentId::Sub(1));
        let (id, _dir) = start_background(&mut ctx, "sleep 30").await;

        let stop = TaskStopTool
            .execute(&mut ctx, TaskStopInput { id })
            .await
            .expect("task_stop executes");
        assert!(!stop.is_error);
        assert_eq!(ctx.task_registry().status(id), Some(TaskStatus::Killed));
    }

    #[tokio::test]
    async fn main_can_stop_a_sub_agents_task() {
        let mut ctx = DummyToolContext::default().with_agent_id(AgentId::Sub(1));
        let (id, _dir) = start_background(&mut ctx, "sleep 30").await;
        let mut ctx = ctx.with_agent_id(AgentId::Main);

        let stop = TaskStopTool
            .execute(&mut ctx, TaskStopInput { id })
            .await
            .expect("task_stop executes");
        assert!(!stop.is_error);
        assert_eq!(ctx.task_registry().status(id), Some(TaskStatus::Killed));
        assert_eq!(
            ctx.task_registry().summary(id).unwrap().owner,
            AgentId::Sub(1)
        );
    }

    /// The live listing on an error outcome shows the caller's own
    /// running tasks and nobody else's.
    #[tokio::test]
    async fn error_outcome_lists_only_callers_live_tasks() {
        let mut ctx = DummyToolContext::default().with_agent_id(AgentId::Sub(1));
        let (own_id, _dir) = start_background(&mut ctx, "sleep 30").await;
        let registry = ctx.task_registry();
        let (foreign_id, _cancel) = register_foreign(&registry, AgentId::Sub(2), "sibling work");

        let outcome = stop_task(&mut ctx, 999).await;
        assert!(outcome.is_error);
        let wire = extract_text(&outcome.content);
        assert!(
            wire.contains(&format!("#{own_id} (sleep 30)")),
            "wire: {wire:?}"
        );
        assert!(!wire.contains(&format!("#{foreign_id}")), "wire: {wire:?}");
    }

    /// Output source standing in for an agent-backed task: no
    /// streams, just an optional report like the production driver
    /// stores at finish.
    struct StubAgentOutput {
        report: std::sync::Mutex<Option<String>>,
    }

    impl aj_agent::tool::TaskOutputSource for StubAgentOutput {
        fn snapshot(&self) -> aj_agent::tool::TaskRead {
            aj_agent::tool::TaskRead {
                report: self.report.lock().unwrap().clone(),
                ..aj_agent::tool::TaskRead::default()
            }
        }
    }

    /// Stopping a finished agent-backed task returns its stored report.
    #[tokio::test]
    async fn stopping_a_finished_agent_task_returns_its_report() {
        use aj_agent::events::AgentId;
        use aj_agent::tool::{TaskKind, TaskStatus};
        use std::sync::Arc;

        let mut ctx = DummyToolContext::default();
        let registry = ctx.task_registry();
        let output = Arc::new(StubAgentOutput {
            report: std::sync::Mutex::new(None),
        });
        let output_dyn: Arc<dyn aj_agent::tool::TaskOutputSource> =
            Arc::<StubAgentOutput>::clone(&output);
        let (id, _cancel) = registry.register_unowned_for_test(
            AgentId::Main,
            "test-call".to_string(),
            TaskKind::Agent {
                agent_id: 2,
                task: "investigate".to_string(),
            },
            "agent 2".to_string(),
            output_dyn,
        );

        // Terminal: the stored report is the body.
        *output.report.lock().unwrap() = Some("the final report".to_string());
        registry.set_status(id, TaskStatus::Exited(Some(0)));
        let finished = stop_task(&mut ctx, id).await;
        assert!(!finished.is_error);
        let wire = extract_text(&finished.content);
        assert!(
            wire.contains("finished: agent 2 \u{2014} exit code 0"),
            "wire: {wire:?}"
        );
        assert!(wire.contains("the final report"), "wire: {wire:?}");
        match &finished.details {
            ToolDetails::Text { body, .. } => assert_eq!(body, "the final report"),
            other => panic!("expected Text details, got {other:?}"),
        }
    }
}

/// End-to-end cover for the identity the scoping rests on: a real
/// [`aj_agent::Agent`] driving a real sub-agent through the production
/// [`ToolContext`], with the real `agent` / `bash` / `task_stop`
/// tools and a scripted provider.
#[cfg(test)]
mod production_identity_tests {
    use std::sync::Arc;

    use aj_agent::events::AgentId;
    use aj_agent::tool::{TaskKind, TaskOutputSource, TaskRead};
    use aj_agent::{Agent, AgentSeed, TaskRegistry};
    use aj_models::provider::Provider;
    use aj_models::registry::{InputModality, ModelCost, ModelInfo};
    use aj_models::scripted::{ExhaustedBehavior, ProviderScript, ScriptedProvider};
    use aj_models::streaming::{AssistantMessageEvent, DoneReason};
    use aj_models::types::{
        AssistantContent, AssistantMessage, StopReason, StreamOptions, TextContent, ToolCall,
        UserContent,
    };

    use super::TaskStopTool;
    use crate::tools::agent::AgentTool;
    use crate::tools::bash::BashTool;

    const SCRIPTED: &str = "scripted";

    fn model_info() -> ModelInfo {
        ModelInfo {
            custom_auth: None,
            provider_name: None,
            supports_tools: true,
            output: vec![aj_models::registry::InputModality::Text],
            id: SCRIPTED.to_string(),
            name: SCRIPTED.to_string(),
            family: None,
            api: SCRIPTED.to_string(),
            provider: SCRIPTED.to_string(),
            base_url: "scripted://internal".to_string(),
            reasoning: false,
            reasoning_options: Vec::new(),
            supports_verbosity: false,
            default_verbosity: None,
            speed_modes: Vec::new(),
            default_speed: None,
            input: vec![InputModality::Text],
            cost: ModelCost::default(),
            context_window: 0,
            max_tokens: 0,
        }
    }

    fn message(content: Vec<AssistantContent>, stop_reason: StopReason) -> AssistantMessage {
        AssistantMessage {
            content,
            api: SCRIPTED.to_string(),
            provider: SCRIPTED.to_string(),
            model: SCRIPTED.to_string(),
            account: None,
            response_id: None,
            usage: Default::default(),
            stop_reason,
            error: None,
            timestamp: 0,
        }
    }

    /// One scripted inference that finalizes on a single tool call.
    fn call(id: &str, tool: &str, arguments: serde_json::Value) -> Vec<AssistantMessageEvent> {
        script(
            message(
                vec![AssistantContent::ToolCall(ToolCall {
                    is_raw: false,
                    id: id.to_string(),
                    name: tool.to_string(),
                    arguments,
                })],
                StopReason::ToolUse,
            ),
            DoneReason::ToolUse,
        )
    }

    /// One scripted inference that finalizes on text.
    fn text(body: &str) -> Vec<AssistantMessageEvent> {
        script(
            message(
                vec![AssistantContent::Text(TextContent {
                    text: body.to_string(),
                    text_signature: None,
                })],
                StopReason::Stop,
            ),
            DoneReason::Stop,
        )
    }

    fn script(message: AssistantMessage, reason: DoneReason) -> Vec<AssistantMessageEvent> {
        vec![
            AssistantMessageEvent::Start {
                partial: message.clone(),
            },
            AssistantMessageEvent::Done { reason, message },
        ]
    }

    /// Stands in for a task with no driver behind it.
    struct NoOutput;

    impl TaskOutputSource for NoOutput {
        fn snapshot(&self) -> TaskRead {
            TaskRead::default()
        }
    }

    fn text_of(content: &[UserContent]) -> String {
        content
            .iter()
            .filter_map(|c| match c {
                UserContent::Text(t) => Some(t.text.as_str()),
                UserContent::Image(_) => None,
            })
            .collect::<Vec<_>>()
            .join("")
    }

    /// A sub-agent resolves the task it started and is refused the
    /// main agent's, with every identity coming from the production
    /// wrapper rather than a test double.
    #[tokio::test]
    async fn sub_agent_stops_its_own_task_but_not_mains() {
        // The child's command is recorded here, and killed when the test ends.
        let store = aj_agent::store::MemoryStore::default();
        let _commands = crate::testing::RecordedCommands(store.clone());
        let registry = TaskRegistry::new(Arc::new(store.clone()));
        // Main's task takes id #1; the child's backgrounded command
        // takes #2, so the scripted calls can name both up front.
        let (main_task, main_cancel) = registry.register_unowned_for_test(
            AgentId::Main,
            "test-call".to_string(),
            TaskKind::Bash {
                command: "sleep 30".to_string(),
            },
            "main work".to_string(),
            Arc::new(NoOutput),
        );
        assert_eq!(main_task, 1);

        let scripts = vec![
            call("p-1", "agent", serde_json::json!({"task": "work"})),
            call(
                "c-1",
                "bash",
                serde_json::json!({
                    "command": "sleep 30",
                    "description": "child background work",
                    "run_in_background": true,
                }),
            ),
            call("c-2", "task_stop", serde_json::json!({"id": 2})),
            call("c-3", "task_stop", serde_json::json!({"id": 1})),
            text("child done"),
            text("parent done"),
        ]
        .into_iter()
        .map(ProviderScript::from_events)
        .collect();
        let provider: Arc<dyn Provider> =
            Arc::new(ScriptedProvider::new(scripts).on_exhausted(ExhaustedBehavior::Panic));

        // The child's task leaves its files here.
        let dir = tempfile::TempDir::new().expect("create temp dir");
        let mut agent = Agent::with_provider(
            std::env::temp_dir(),
            vec![
                AgentTool.into(),
                BashTool::new(false, Some(dir.path().to_path_buf())).into(),
                TaskStopTool.into(),
            ],
            Vec::new(),
            provider,
            Arc::new(model_info()),
            StreamOptions::default(),
            None,
            Arc::new(store.clone()),
            registry.clone(),
        );
        agent.seed_session(AgentSeed {
            assembled_system_prompt: Some("test system prompt".to_string()),
            ..AgentSeed::default()
        });
        agent
            .run_single_turn("delegate".to_string())
            .await
            .expect("turn");

        // Every `task_stop` result, in completion order, with the
        // agent that asked.
        let results = store.tool_results().into_iter();
        let stops: Vec<(AgentId, bool, String)> = results
            .filter(|(_, result)| result.tool_name == "task_stop")
            .map(|(agent, result)| (agent, result.is_error, text_of(&result.content)))
            .collect();
        assert_eq!(stops.len(), 2, "both stops reported: {stops:?}");

        let (own_agent, own_error, own_wire) = &stops[0];
        assert_eq!(*own_agent, AgentId::Sub(1));
        assert!(!own_error, "the child's own task must resolve: {own_wire}");
        assert!(
            own_wire.contains("Background task #2 finished"),
            "wire: {own_wire}"
        );

        assert_eq!(registry.status(2), Some(aj_agent::tool::TaskStatus::Killed));
        assert!(!main_cancel.is_cancelled(), "the parent task stays running");
        let (main_agent, main_error, main_wire) = &stops[1];
        assert_eq!(*main_agent, AgentId::Sub(1));
        assert!(main_error, "Main's task must be refused: {main_wire}");
        assert!(
            main_wire.contains("Background task #1 belongs to another agent"),
            "wire: {main_wire}"
        );
    }
}
