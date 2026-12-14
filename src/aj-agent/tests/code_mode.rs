use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aj_agent::bus::SubscriptionHandle;
use aj_agent::events::AgentEvent;
use aj_agent::events::AgentId;
use aj_agent::hooks::BeforeToolCallOutcome;
use aj_agent::message::{AgentMessage, AgentMessageKind};
use aj_agent::store::{SessionStore, StoreFuture, SubAgentStart};
use aj_agent::tool::{
    ErasedToolDefinition, TaskKind, TaskStatus, ToolContext, ToolDefinition, ToolDetails,
    ToolOutcome,
};
use aj_agent::{Agent, BoxError, TaskRegistry};
use aj_models::provider::Provider;
use aj_models::registry::{InputModality, ModelCost, ModelInfo};
use aj_models::scripted::{ExhaustedBehavior, ScriptedProvider};
use aj_models::streaming::AssistantMessageEventStream;
use aj_models::types::{
    AssistantContent, AssistantMessage, Context, Message, SimpleStreamOptions, StopReason,
    StreamOptions, ToolCall, ToolInputFormat, UserContent,
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

// Deadlines diagnose a stuck test. Ordering and progress are established by latches.
async fn bounded<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(20), future)
        .await
        .expect("Code Mode operation did not finish")
}

#[derive(Default)]
struct RecordingProvider {
    replies: Mutex<VecDeque<AssistantMessage>>,
    contexts: Mutex<Vec<Context>>,
    release_at_inference: Mutex<Option<CancellationToken>>,
}

impl RecordingProvider {
    fn enqueue(&self, name: &str, arguments: Value) {
        let mut reply = AssistantMessage::empty();
        reply.stop_reason = StopReason::ToolUse;
        reply.content.push(AssistantContent::ToolCall(ToolCall {
            is_raw: name == "exec",
            id: format!("call-{}", rand::random::<u64>()),
            name: name.into(),
            arguments,
        }));
        self.replies.lock().unwrap().push_back(reply);
    }

    fn done(&self) {
        let mut reply = AssistantMessage::empty();
        reply.stop_reason = StopReason::Stop;
        self.replies.lock().unwrap().push_back(reply);
    }
}

impl Provider for RecordingProvider {
    fn supports_freeform_tools(&self) -> bool {
        true
    }

    fn stream(&self, _: &ModelInfo, _: &Context, _: &StreamOptions) -> AssistantMessageEventStream {
        panic!("Agent must call stream_simple")
    }

    fn stream_simple(
        &self,
        model: &ModelInfo,
        context: &Context,
        options: &SimpleStreamOptions,
    ) -> AssistantMessageEventStream {
        self.contexts.lock().unwrap().push(context.clone());
        if let Some(release) = self.release_at_inference.lock().unwrap().take() {
            release.cancel();
        }
        let mut reply = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .expect("unexpected inference");
        reply.api.clone_from(&model.api);
        reply.provider.clone_from(&model.provider);
        reply.model.clone_from(&model.id);
        ScriptedProvider::from_messages(vec![reply], 1024, Duration::ZERO)
            .on_exhausted(ExhaustedBehavior::Panic)
            .stream_simple(model, context, options)
    }
}

fn model(eligible: bool) -> ModelInfo {
    ModelInfo {
        custom_auth: None,
        provider_name: None,
        supports_tools: true,
        output: vec![aj_models::registry::InputModality::Text],
        id: if eligible {
            "gpt-6-astra"
        } else {
            "unsupported-test-model"
        }
        .into(),
        name: "Code Mode integration".into(),
        family: None,
        api: "openai-responses".into(),
        provider: "openai".into(),
        base_url: "scripted://internal".into(),
        reasoning: false,
        reasoning_options: vec![],
        inherit_parent_context: false,
        supports_verbosity: false,
        default_verbosity: None,
        speed_modes: vec![],
        default_speed: None,
        input: vec![InputModality::Text],
        cost: ModelCost::default(),
        context_window: 128_000,
        max_tokens: 4096,
    }
}

struct Harness {
    agent: Agent,
    provider: Arc<RecordingProvider>,
    events: Arc<Mutex<Vec<AgentEvent>>>,
    registry: TaskRegistry,
    /// The agent's store and the registry's: it holds what waits for
    /// the agent and what the agent stored.
    waiting: aj_agent::store::MemoryStore,
    _subscription: SubscriptionHandle,
}

impl Harness {
    fn new(eligible: bool, tools: Vec<ErasedToolDefinition>) -> Self {
        Self::with_model(model(eligible), tools)
    }

    fn with_model(model: ModelInfo, tools: Vec<ErasedToolDefinition>) -> Self {
        let waiting = aj_agent::store::MemoryStore::default();
        Self::on(Arc::new(waiting.clone()), waiting, model, tools)
    }

    /// A harness whose agent stores into `store`. Its task registry is
    /// on `waiting`.
    fn on(
        store: Arc<dyn aj_agent::store::SessionStore>,
        waiting: aj_agent::store::MemoryStore,
        model: ModelInfo,
        tools: Vec<ErasedToolDefinition>,
    ) -> Self {
        let provider = Arc::new(RecordingProvider::default());
        let registry = TaskRegistry::new(Arc::new(waiting.clone()));
        let mut agent = Agent::with_provider(
            std::env::current_dir().unwrap(),
            tools,
            vec![],
            Arc::<RecordingProvider>::clone(&provider),
            Arc::new(model),
            StreamOptions::default(),
            None,
            store,
            registry.clone(),
        );
        agent.set_code_mode(true);
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        let subscription = agent.subscribe(Arc::new(move |event| {
            sink.lock().unwrap().push(event.clone());
            Box::pin(async {})
        }));
        Self {
            agent,
            provider,
            events,
            registry,
            waiting,
            _subscription: subscription,
        }
    }

    async fn prompt(&mut self) {
        bounded(
            self.agent
                .prompt("exercise code mode".into(), CancellationToken::new()),
        )
        .await
        .unwrap();
    }

    async fn exec(&mut self, source: &str) {
        self.provider.enqueue("exec", json!(source));
        self.provider.done();
        self.prompt().await;
    }

    fn result(&self, name: &str) -> String {
        self.agent
            .messages()
            .iter()
            .rev()
            .find_map(|message| match message.as_stored_wire() {
                Some(Message::ToolResult(result)) if result.tool_name == name => {
                    Some(text(&result.content))
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("no {name} result"))
    }

    fn cell(&self) -> (usize, String) {
        let tasks = self.registry.snapshot();
        assert_eq!(tasks.len(), 1, "one live script must register one task");
        let TaskKind::CodeMode { cell_id } = &tasks[0].kind else {
            panic!("expected a Code Mode task")
        };
        assert_eq!(tasks[0].status, TaskStatus::Running);
        (tasks[0].id, cell_id.clone())
    }

    fn assert_no_task_notice(&self) {
        assert!(
            self.waiting
                .notifications(aj_agent::events::AgentId::Main)
                .is_empty()
        );
        assert!(
            !self
                .agent
                .messages()
                .iter()
                .any(|message| matches!(&message.kind, AgentMessageKind::TaskNotification(_)))
        );
    }

    async fn collect(&mut self, cell_id: &str) {
        self.provider.enqueue("wait", json!({"cell_id": cell_id}));
        self.provider.done();
        self.prompt().await;
        self.settled().await;
    }

    /// Wait until every task of the registry has ended.
    async fn settled(&self) {
        for task in self.registry.snapshot() {
            bounded(self.registry.wait_terminal(task.id)).await;
        }
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.registry.shutdown();
    }
}

fn text(content: &[UserContent]) -> String {
    content
        .iter()
        .filter_map(|item| match item {
            UserContent::Text(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn outcome(value: &str, is_error: bool) -> ToolOutcome {
    ToolOutcome {
        structured_content: Some(json!({"value": value})),
        content: vec![UserContent::text(value)],
        details: ToolDetails::Text {
            summary: value.into(),
            body: value.into(),
        },
        is_error,
    }
}

#[derive(Deserialize, JsonSchema)]
struct EchoInput {
    value: String,
}

#[derive(Clone, Default)]
struct Echo(Arc<Mutex<Vec<String>>>);

impl ToolDefinition for Echo {
    type Input = EchoInput;
    fn name(&self) -> &'static str {
        "echo"
    }
    fn description(&self) -> &'static str {
        "Echo a value for composition"
    }
    fn output_schema(&self) -> Option<Value> {
        Some(
            json!({"type":"object", "properties":{"value":{"type":"string"}}, "required":["value"]}),
        )
    }
    async fn execute(
        &self,
        _: &mut dyn ToolContext,
        input: EchoInput,
    ) -> Result<ToolOutcome, BoxError> {
        self.0.lock().unwrap().push(input.value.clone());
        if input.value == "throw" {
            return Err("nested failure".into());
        }
        Ok(outcome(&input.value, false))
    }
}

#[derive(Clone, Default)]
struct Gate {
    entered: CancellationToken,
    release: CancellationToken,
    dropped: CancellationToken,
    finished: CancellationToken,
}

#[derive(Clone)]
struct DirectEcho(Echo);

impl ToolDefinition for DirectEcho {
    type Input = EchoInput;
    fn name(&self) -> &'static str {
        "echo"
    }
    fn description(&self) -> &'static str {
        "Echo through a direct model call"
    }
    fn code_mode_exposure(&self) -> aj_agent::tool::CodeModeExposure {
        aj_agent::tool::CodeModeExposure::DirectOnly
    }
    async fn execute(
        &self,
        ctx: &mut dyn ToolContext,
        input: EchoInput,
    ) -> Result<ToolOutcome, BoxError> {
        self.0.execute(ctx, input).await
    }
}

#[tokio::test]
async fn tool_exposure_controls_catalog_direct_dispatch_and_live_nested_dispatch() {
    let echo = Echo::default();
    let gate = Gate::default();
    let mut h = Harness::new(true, vec![echo.clone().into(), gate.clone().into()]);
    h.exec(
        r#"yield_control(); await tools.gate({});
try { await tools.echo({value: "nested"}); } catch (e) { text(String(e)); }"#,
    )
    .await;
    bounded(gate.entered.cancelled()).await;
    let (_, cell_id) = h.cell();
    h.agent
        .set_tools(vec![DirectEcho(echo.clone()).into(), gate.clone().into()]);
    // The existing cell still has an echo binding. Refresh dispatch policy
    // before releasing it, so rejection must occur at the host boundary.
    *h.provider.release_at_inference.lock().unwrap() = Some(gate.release.clone());
    h.collect(&cell_id).await;
    assert!(h.result("wait").contains("not available inside exec"));
    assert!(echo.0.lock().unwrap().is_empty());
    h.provider.enqueue("echo", json!({"value":"direct"}));
    h.provider.done();
    h.prompt().await;
    assert_eq!(*echo.0.lock().unwrap(), ["direct"]);
    let contexts = h.provider.contexts.lock().unwrap();
    let tools = &contexts.last().unwrap().tools;
    assert!(tools.iter().any(|tool| tool.name == "echo"));
    assert!(
        !tools
            .iter()
            .find(|tool| tool.name == "exec")
            .unwrap()
            .description
            .contains("tools.echo(")
    );
}

impl ToolDefinition for Gate {
    type Input = Value;
    fn name(&self) -> &'static str {
        "gate"
    }
    fn description(&self) -> &'static str {
        "Wait for the test's explicit release"
    }
    async fn execute(&self, _: &mut dyn ToolContext, _: Value) -> Result<ToolOutcome, BoxError> {
        let _drop = self.dropped.clone().drop_guard();
        self.entered.cancel();
        self.release.cancelled().await;
        self.finished.cancel();
        Ok(outcome("released", false))
    }
}

#[tokio::test]
async fn eligible_catalog_exposes_raw_exec_and_json_wait_with_js_discovery() {
    let echo = Echo::default();
    let mut h = Harness::new(true, vec![echo.clone().into()]);
    h.exec(
        r#"
const entry = ALL_TOOLS.find(t => t.name === "echo");
text(entry);
text(await tools[entry.name]({value: "native-js-result"}));
"#,
    )
    .await;
    let contexts = h.provider.contexts.lock().unwrap();
    assert_eq!(contexts.len(), 2);
    let tools = &contexts[0].tools;
    assert_eq!(
        tools.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
        ["exec", "wait"]
    );
    assert!(matches!(
        tools[0].input_format,
        Some(ToolInputFormat::Grammar { .. })
    ));
    assert_eq!(
        tools[0]
            .description
            .matches("exec tool declaration:")
            .count(),
        1,
        "the model receives each nested declaration once"
    );
    assert!(tools[0].description.contains("value: string"));
    assert!(tools[1].input_format.is_none());
    assert_eq!(
        tools[1].parameters["properties"]["cell_id"]["type"],
        "string"
    );
    let result = h.result("exec");
    assert!(result.contains("Script completed"), "{result}");
    assert!(
        result.contains("value: string"),
        "JS discovery must expose schema: {result}"
    );
    assert_eq!(result.matches("exec tool declaration:").count(), 1);
    assert!(result.contains("native-js-result"), "{result}");
    assert_eq!(*echo.0.lock().unwrap(), ["native-js-result"]);
}

#[tokio::test]
async fn recent_seed_models_execute_code_mode() {
    let registry = aj_models::registry::ModelRegistry::from_catalog_with_overrides(
        serde_json::from_str(include_str!("../../aj-models/data/models.json")).unwrap(),
        aj_models::registry::bundled_overrides(),
        "test",
    );
    for provider in ["openai", "openai-codex"] {
        for id in ["gpt-6.2-astra", "gpt-6.2-sol", "gpt-6.3-astra"] {
            let model = registry.get(provider, id).unwrap().clone();
            let echo = Echo::default();
            let mut h = Harness::with_model(model, vec![echo.clone().into()]);
            h.exec(r#"text(await tools.echo({value: "new-model"}));"#)
                .await;
            assert!(h.result("exec").contains("Script completed"));
            assert_eq!(*echo.0.lock().unwrap(), ["new-model"]);
            let contexts = h.provider.contexts.lock().unwrap();
            assert_eq!(
                contexts[0]
                    .tools
                    .iter()
                    .map(|t| t.name.as_str())
                    .collect::<Vec<_>>(),
                ["exec", "wait"],
                "{provider}/{id}"
            );
        }
    }
}

#[tokio::test]
async fn unsupported_model_silently_executes_ordinary_tools() {
    let echo = Echo::default();
    let mut h = Harness::new(false, vec![echo.clone().into()]);
    h.provider.enqueue("echo", json!({"value":"fallback"}));
    h.provider.done();
    h.prompt().await;
    let contexts = h.provider.contexts.lock().unwrap();
    assert_eq!(contexts[0].tools.len(), 1);
    assert_eq!(contexts[0].tools[0].name, "echo");
    assert!(contexts[0].tools[0].input_format.is_none());
    assert_eq!(*echo.0.lock().unwrap(), ["fallback"]);
    assert!(!h.events.lock().unwrap().iter().any(|event| matches!(event,
        AgentEvent::Notice { text, .. } if text.contains("Code Mode")
    )));
}

#[tokio::test]
async fn nested_hooks_and_errors_are_durable_activity_not_provider_history() {
    let echo = Echo::default();
    let mut h = Harness::new(true, vec![echo.clone().into()]);
    h.agent.set_before_tool_call(Some(Arc::new(|ctx, mut args| {
        Box::pin(async move {
            if ctx.tool_name == "echo" {
                if args["value"] == "deny" {
                    return BeforeToolCallOutcome::ShortCircuit {
                        outcome: outcome("policy denied", true),
                    };
                }
                if args["value"] == "rewrite" {
                    args["value"] = json!("private-intermediate");
                }
            }
            BeforeToolCallOutcome::Proceed { args }
        })
    })));
    h.agent.set_after_tool_call(Some(Arc::new(|ctx, result| {
        Box::pin(async move {
            if ctx.tool_name == "echo" && !result.is_error {
                result.structured_content = Some(json!({"value":"after-hook"}));
            }
        })
    })));
    h.exec(
        r#"
const result = await tools.echo({value: "rewrite"});
if (result.value !== "after-hook") throw Error("after hook bypassed");
for (const [value, expected] of [["deny", "policy denied"], ["throw", "nested failure"]]) {
  let caught = false;
  try { await tools.echo({value}); } catch (e) {
    if (!String(e).includes(expected)) throw e;
    caught = true;
  }
  if (!caught) throw Error("nested error did not reject");
}
text("hooks-and-errors-verified");
"#,
    )
    .await;
    assert!(
        h.result("exec").contains("hooks-and-errors-verified"),
        "{}",
        h.result("exec")
    );
    assert_eq!(*echo.0.lock().unwrap(), ["private-intermediate", "throw"]);
    let stored = h.waiting.messages();
    let activity: Vec<_> = stored
        .iter()
        .filter_map(|(_, message)| match &message.kind {
            AgentMessageKind::ToolActivity(activity) => Some(activity),
            _ => None,
        })
        .collect();
    assert_eq!(
        activity.len(),
        6,
        "each nested call needs a durable call/result pair"
    );
    let expected_results = [
        ("private-intermediate", false),
        ("policy denied", true),
        ("nested failure", true),
    ];
    for (pair, (expected, is_error)) in activity.chunks_exact(2).zip(expected_results) {
        assert_eq!(pair[0].cell_id, pair[1].cell_id);
        let Message::Assistant(call) = &pair[0].message else {
            panic!("missing activity call")
        };
        let AssistantContent::ToolCall(call) = &call.content[0] else {
            panic!("missing tool call")
        };
        let Message::ToolResult(result) = &pair[1].message else {
            panic!("missing activity result")
        };
        assert_eq!(call.id, result.tool_call_id);
        assert_eq!(result.tool_name, "echo");
        assert_eq!(result.is_error, is_error);
        assert!(text(&result.content).contains(expected));
    }
    let contexts = h.provider.contexts.lock().unwrap();
    assert_eq!(contexts.len(), 2);
    for message in &contexts[1].messages {
        match message {
            Message::ToolResult(result) => assert_eq!(result.tool_name, "exec"),
            Message::Assistant(message) => {
                for block in &message.content {
                    if let AssistantContent::ToolCall(call) = block {
                        assert_eq!(call.name, "exec");
                    }
                }
            }
            _ => {}
        }
    }
    assert!(
        !serde_json::to_string(&contexts[1])
            .unwrap()
            .contains("private-intermediate")
    );
}

#[tokio::test]
async fn yielded_cell_survives_prompt_completion_and_preserves_store() {
    let gate = Gate::default();
    let mut h = Harness::new(true, vec![gate.clone().into()]);
    h.exec(
        r#"store("saved", {count: 40}); yield_control(); await tools.gate({});
store("saved", {count: load("saved").count + 2}); text("collected-live-cell");"#,
    )
    .await;
    bounded(gate.entered.cancelled()).await;
    assert!(
        !gate.dropped.is_cancelled(),
        "prompt completion killed pending work"
    );
    let (task, cell_id) = h.cell();
    assert!(h.result("exec").contains(&cell_id));
    gate.release.cancel();
    h.collect(&cell_id).await;
    assert!(
        h.result("wait").contains("collected-live-cell"),
        "{}",
        h.result("wait")
    );
    assert_eq!(h.registry.status(task), Some(TaskStatus::Exited(Some(0))));
    h.exec(r#"text(load("saved").count);"#).await;
    assert_eq!(h.result("exec"), "Script completed\n42");
    h.assert_no_task_notice();
}

#[tokio::test]
async fn collecting_a_failed_cell_reports_the_error_only_through_wait() {
    let mut h = Harness::new(true, vec![]);
    h.exec(r#"yield_control(); throw new Error("failed after yield");"#)
        .await;
    let (task, cell_id) = h.cell();
    h.collect(&cell_id).await;
    assert!(h.result("wait").contains("failed after yield"));
    assert_eq!(h.registry.status(task), Some(TaskStatus::Exited(Some(1))));
    h.assert_no_task_notice();
}

#[tokio::test]
async fn removing_tool_between_prompts_revokes_dispatch_from_live_cell() {
    let gate = Gate::default();
    let echo = Echo::default();
    let mut h = Harness::new(true, vec![gate.clone().into(), echo.clone().into()]);
    h.exec(
        r#"yield_control(); await tools.gate({});
try { await tools.echo({value: "forbidden"}); text("revocation bypassed"); }
catch (e) { text(String(e)); }"#,
    )
    .await;
    bounded(gate.entered.cancelled()).await;
    let (_, cell_id) = h.cell();
    h.agent.set_tools(vec![gate.clone().into()]);
    // Release only after the next prompt has installed its dispatch policy.
    *h.provider.release_at_inference.lock().unwrap() = Some(gate.release.clone());
    h.collect(&cell_id).await;
    assert!(
        echo.0.lock().unwrap().is_empty(),
        "a removed tool was dispatched"
    );
    let result = h.result("wait");
    assert!(result.contains("not available"), "{result}");
    assert!(!result.contains("revocation bypassed"), "{result}");
}

#[tokio::test]
async fn registry_stop_cancels_pending_nested_tool() {
    let gate = Gate::default();
    let mut h = Harness::new(true, vec![gate.clone().into()]);
    h.exec("yield_control(); await tools.gate({});").await;
    bounded(gate.entered.cancelled()).await;
    let (task, cell_id) = h.cell();
    assert!(!gate.dropped.is_cancelled(), "tool must still be pending");
    // This is the public registry boundary used by the task_stop builtin.
    assert!(h.registry.kill(task));
    bounded(gate.dropped.cancelled()).await;
    assert!(
        !gate.finished.is_cancelled(),
        "pending tool completed instead of being cancelled"
    );
    assert_eq!(
        bounded(h.registry.wait_terminal(task)).await,
        Some(TaskStatus::Killed)
    );
    let notices = h.waiting.notifications(aj_agent::events::AgentId::Main);
    assert_eq!(notices.len(), 1);
    assert_eq!(
        notices[0].body,
        format!("Code Mode cell {cell_id} cancelled.")
    );
}

#[tokio::test]
async fn session_root_shutdown_cancels_pending_nested_tool() {
    let gate = Gate::default();
    let mut h = Harness::new(true, vec![gate.clone().into()]);
    h.exec("yield_control(); await tools.gate({});").await;
    bounded(gate.entered.cancelled()).await;
    let (task, _) = h.cell();
    assert!(!gate.dropped.is_cancelled(), "tool must still be pending");
    h.registry.shutdown();
    bounded(gate.dropped.cancelled()).await;
    assert!(!gate.finished.is_cancelled());
    assert_eq!(
        bounded(h.registry.wait_terminal(task)).await,
        Some(TaskStatus::Killed)
    );
}

#[tokio::test]
async fn promise_all_admits_parallel_tools_before_either_finishes() {
    let first = Gate::default();
    let second = Gate::default();
    let mut second_tool: ErasedToolDefinition = second.clone().into();
    second_tool.name = "second_gate".into();
    let mut h = Harness::new(true, vec![first.clone().into(), second_tool]);
    h.exec("yield_control(); await Promise.all([tools.gate({}), tools.second_gate({})]); text('both finished');").await;
    bounded(first.entered.cancelled()).await;
    bounded(second.entered.cancelled()).await;
    assert!(!first.finished.is_cancelled());
    assert!(!second.finished.is_cancelled());
    let (_, cell) = h.cell();
    first.release.cancel();
    second.release.cancel();
    h.collect(&cell).await;
    assert!(h.result("wait").contains("both finished"));
}

#[derive(Clone)]
struct Stop;

#[derive(Deserialize, JsonSchema)]
struct StopInput {
    id: usize,
}

impl ToolDefinition for Stop {
    type Input = StopInput;
    fn name(&self) -> &'static str {
        "stop"
    }
    fn description(&self) -> &'static str {
        "Stop a cell's task"
    }
    fn execution_mode(&self) -> aj_agent::tool::ExecutionMode {
        aj_agent::tool::ExecutionMode::Control
    }
    async fn execute(
        &self,
        ctx: &mut dyn ToolContext,
        input: StopInput,
    ) -> Result<ToolOutcome, BoxError> {
        let id = input.id;
        let registry = ctx.task_registry();
        assert!(registry.kill(id));
        assert_eq!(registry.wait_terminal(id).await, Some(TaskStatus::Killed));
        Ok(outcome("stopped", false))
    }
}

#[tokio::test]
async fn control_call_can_stop_a_cell_holding_a_sequential_resource_permit() {
    let gate = Gate::default();
    let mut exclusive: ErasedToolDefinition = gate.clone().into();
    exclusive.execution_mode = aj_agent::tool::ExecutionMode::Sequential;
    let mut h = Harness::new(true, vec![exclusive, Stop.into()]);
    h.exec("yield_control(); await tools.gate({});").await;
    bounded(gate.entered.cancelled()).await;
    let (task, _) = h.cell();
    h.exec(&format!("text(await tools.stop({{id: {task}}}));"))
        .await;
    assert!(h.result("exec").contains("stopped"));
    assert!(gate.dropped.is_cancelled());
    assert!(!gate.finished.is_cancelled());
}

/// A call that runs a child agent is awaited through a cancel, not
/// dropped. One that still waits for its permits has started nothing, so
/// stopping its cell does not wait for the calls of other cells that hold
/// them.
#[tokio::test]
async fn stopping_a_cell_does_not_wait_for_permits_its_child_call_never_got() {
    let holder = Gate::default();
    let mut exclusive: ErasedToolDefinition = holder.clone().into();
    exclusive.execution_mode = aj_agent::tool::ExecutionMode::Sequential;
    let child = Gate::default();
    let mut delegate: ErasedToolDefinition = child.clone().into();
    delegate.name = "delegate".into();
    delegate.runs_child_agent = true;
    let mut h = Harness::new(true, vec![exclusive, delegate]);
    h.exec("yield_control(); await tools.gate({});").await;
    bounded(holder.entered.cancelled()).await;
    h.exec("yield_control(); await tools.delegate({});").await;
    let called = |event: &AgentEvent| matches!(event, AgentEvent::ToolExecutionStart { tool, .. } if tool == "delegate");
    bounded(async {
        while !h.events.lock().unwrap().iter().any(called) {
            tokio::task::yield_now().await;
        }
    })
    .await;
    let waiting = h.registry.snapshot().last().expect("the second cell").id;

    assert!(h.registry.kill(waiting));
    assert_eq!(
        bounded(h.registry.wait_terminal(waiting)).await,
        Some(TaskStatus::Killed)
    );
    assert!(!child.entered.is_cancelled(), "the call never started");
    assert!(!holder.dropped.is_cancelled(), "the other cell goes on");
}

#[tokio::test]
async fn disabling_code_mode_cancels_open_cells_before_ordinary_calls_resume() {
    let gate = Gate::default();
    let echo = Echo::default();
    let mut h = Harness::new(true, vec![gate.clone().into(), echo.clone().into()]);
    h.exec("yield_control(); await tools.gate({});").await;
    bounded(gate.entered.cancelled()).await;
    let (task, _) = h.cell();
    h.agent.set_code_mode(false);
    h.provider.enqueue("echo", json!({"value":"ordinary"}));
    h.provider.done();
    h.prompt().await;
    assert!(gate.dropped.is_cancelled());
    assert_eq!(h.registry.status(task), Some(TaskStatus::Killed));
    assert_eq!(*echo.0.lock().unwrap(), ["ordinary"]);
    assert!(
        h.provider
            .contexts
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .tools
            .iter()
            .all(|t| t.name != "exec")
    );
}

#[tokio::test]
async fn session_shutdown_cancels_a_cell_whose_foreground_prompt_was_dropped() {
    let gate = Gate::default();
    let mut h = Harness::new(true, vec![gate.clone().into()]);
    h.provider.enqueue("exec", json!("await tools.gate({});"));
    let mut prompt = Box::pin(h.agent.prompt("start".into(), CancellationToken::new()));
    bounded(async {
        tokio::select! {
            result = &mut prompt => panic!("prompt finished before the gate: {result:?}"),
            _ = gate.entered.cancelled() => {},
        }
    })
    .await;
    assert!(
        h.registry.snapshot().is_empty(),
        "exec must not have yielded yet"
    );
    drop(prompt);
    assert!(!gate.dropped.is_cancelled());
    h.registry.shutdown();
    bounded(gate.dropped.cancelled()).await;
    assert!(!gate.finished.is_cancelled());
}

#[tokio::test]
async fn committed_store_survives_disabling_and_reenabling_code_mode() {
    let mut h = Harness::new(true, vec![]);
    h.exec(r#"store("saved", {answer: 42});"#).await;
    h.agent.set_code_mode(false);
    h.provider.done();
    h.prompt().await;
    h.agent.set_code_mode(true);
    h.exec(r#"text(load("saved").answer);"#).await;
    assert!(h.result("exec").contains("42"));
    assert_eq!(
        h.waiting
            .stored()
            .iter()
            .filter(|stored| matches!(stored, aj_agent::store::Stored::CodeMode { .. }))
            .count(),
        1
    );
}

/// A session store that stores messages and answers each Code Mode write
/// with what `code_mode_store` returns.
struct CodeModeWrites<F>(F);

impl<F, Fut> SessionStore for CodeModeWrites<F>
where
    F: Fn() -> Fut + Send + Sync,
    Fut: Future<Output = Result<u64, BoxError>> + Send + 'static,
{
    fn turn_started(&self, _: AgentId) -> StoreFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn turn_ended(&self, _: AgentId, _: aj_agent::store::TurnEnd) -> StoreFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }

    fn message<'a>(&'a self, _: AgentId, _: &'a AgentMessage) -> StoreFuture<'a, u64> {
        Box::pin(async { Ok(1) })
    }

    fn sub_agent_start<'a>(
        &'a self,
        _: &'a SubAgentStart,
    ) -> StoreFuture<'a, aj_agent::store::SubAgentStarted> {
        Box::pin(async {
            Ok(aj_agent::store::SubAgentStarted {
                seq: 1,
                context: Vec::new(),
            })
        })
    }

    fn sub_agent_end<'a>(
        &'a self,
        _: usize,
        _: aj_agent::store::RunEnd<'a>,
        _: Option<&'a AgentMessage>,
    ) -> StoreFuture<'a, ()> {
        Box::pin(async { Ok(()) })
    }

    fn code_mode_store<'a>(
        &'a self,
        _: AgentId,
        _: &'a std::collections::BTreeMap<String, Value>,
    ) -> StoreFuture<'a, u64> {
        Box::pin((self.0)())
    }

    fn waiting(&self, _: AgentId) -> aj_agent::queue::WaitingList {
        Default::default()
    }

    fn take_waiting(
        &self,
        _: AgentId,
        _: aj_agent::queue::WaitingKind,
    ) -> StoreFuture<'_, Option<AgentMessage>> {
        Box::pin(async { Ok(None) })
    }
}

#[tokio::test]
async fn store_failure_is_fatal_even_after_the_store_recovers() {
    let failing = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let fails = Arc::clone(&failing);
    let store = Arc::new(CodeModeWrites(move || {
        let fails = fails.load(std::sync::atomic::Ordering::SeqCst);
        async move {
            if fails {
                Err("injected store acknowledgment failure".into())
            } else {
                Ok(1)
            }
        }
    }));
    let mut h = Harness::on(store, Default::default(), model(true), vec![]);
    h.provider.enqueue("exec", json!(r#"store("saved", 42);"#));
    let error = bounded(h.agent.prompt("save".into(), CancellationToken::new()))
        .await
        .expect_err("an uncertain commit cannot become an ordinary tool error");
    assert!(
        error.to_string().contains("store acknowledgment failure"),
        "{error}"
    );
    assert_eq!(h.provider.contexts.lock().unwrap().len(), 1);
    failing.store(false, std::sync::atomic::Ordering::SeqCst);
    h.agent.set_code_mode(false);
    assert!(
        bounded(h.agent.prompt("continue".into(), CancellationToken::new()))
            .await
            .is_err()
    );
    assert_eq!(h.provider.contexts.lock().unwrap().len(), 1);
    h.registry.shutdown();
}

#[tokio::test]
async fn background_store_failure_during_admission_prevents_the_next_inference() {
    let entered = CancellationToken::new();
    let release = CancellationToken::new();
    let starts = std::sync::atomic::AtomicUsize::new(0);
    let store = Arc::new(CodeModeWrites({
        let entered = entered.clone();
        let release = release.clone();
        move || {
            let entered = entered.clone();
            let release = release.clone();
            async move {
                entered.cancel();
                release.cancelled().await;
                Err("injected background acknowledgment failure".into())
            }
        }
    }));
    let mut h = Harness::on(store, Default::default(), model(true), vec![]);
    let registry = h.registry.clone();
    let _listener = h.agent.subscribe(Arc::new(move |event| {
        let next = matches!(event, AgentEvent::MessageStart { .. })
            && starts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1;
        let entered = entered.clone();
        let release = release.clone();
        let registry = registry.clone();
        Box::pin(async move {
            if next {
                entered.cancelled().await;
                let task = registry
                    .snapshot()
                    .into_iter()
                    .find(|task| matches!(task.kind, TaskKind::CodeMode { .. }))
                    .expect("the yielded cell must be tracked");
                release.cancel();
                registry.kill(task.id);
                // Completion owns the commit. Terminal task status proves the
                // failed acknowledgment settled before admission can continue.
                registry.wait_terminal(task.id).await;
            }
        })
    }));
    h.provider
        .enqueue("exec", json!(r#"yield_control(); store("saved", 42);"#));
    h.provider.done();
    let result = bounded(h.agent.prompt("save".into(), CancellationToken::new())).await;
    h.registry.shutdown();
    assert!(result.is_err());
    assert_eq!(
        h.provider.contexts.lock().unwrap().len(),
        1,
        "known store failure must prevent the provider request, not merely reject its response"
    );
}

#[tokio::test]
async fn exit_cannot_be_caught_and_keeps_only_prior_store_writes() {
    let echo = Echo::default();
    let mut h = Harness::new(true, vec![echo.clone().into()]);
    h.exec(
        r#"store("phase", "before"); text("before");
try { exit(); } catch { text("caught"); }
finally { store("phase", "after"); await tools.echo({value: "after"}); }"#,
    )
    .await;
    assert_eq!(h.result("exec"), "Script completed\nbefore");
    assert!(echo.0.lock().unwrap().is_empty());
    h.exec(r#"text(load("phase"));"#).await;
    assert_eq!(h.result("exec"), "Script completed\nbefore");
}

#[tokio::test]
async fn server_output_budget_preserves_loss_notices_and_does_not_duplicate_errors() {
    let mut h = Harness::new(true, vec![]);
    // Exceed the collector's byte bound as well as the much smaller observation budget.
    h.exec("// @exec: {\"max_output_tokens\": 8}\ntext('HEAD' + 'x'.repeat(2 * 1024 * 1024) + 'TAIL');").await;
    let output = h.result("exec");
    assert!(output.contains("HEAD"), "{output}");
    assert!(output.contains("TAIL"), "{output}");
    assert!(
        output.contains("Code Mode session output limit reached"),
        "{output}"
    );
    assert!(
        output.len() < 1024,
        "observation budget not applied: {} bytes",
        output.len()
    );
    h.exec("content([{type: 'text', text: 'forwarded'}]); throw Error('unique failure');")
        .await;
    let output = h.result("exec");
    assert!(output.starts_with("Script failed\nforwarded\n"), "{output}");
    assert_eq!(output.matches("unique failure").count(), 1, "{output}");
    h.exec("// @exec: {\"max_output_tokens\": 0}\nthrow Error('hidden diagnostic');")
        .await;
    let output = h.result("exec");
    assert!(output.starts_with("Script failed"), "{output}");
    assert!(!output.contains("hidden diagnostic"), "{output}");
}

#[tokio::test]
async fn wait_and_terminate_apply_their_own_output_budgets() {
    for terminate in [false, true] {
        let gate = Gate::default();
        let mut h = Harness::new(true, vec![gate.clone().into()]);
        h.exec(
            r#"yield_control(); text("HEAD" + "x".repeat(1000) + "TAIL"); await tools.gate({});"#,
        )
        .await;
        bounded(gate.entered.cancelled()).await;
        let (_, cell_id) = h.cell();
        if !terminate {
            gate.release.cancel();
        }
        h.provider.enqueue(
            "wait",
            json!({"cell_id": cell_id, "terminate": terminate, "max_tokens": 2}),
        );
        h.provider.done();
        h.prompt().await;
        h.settled().await;
        h.assert_no_task_notice();
        let output = h.result("wait");
        assert!(
            output.contains(if terminate {
                "Script terminated"
            } else {
                "Script completed"
            }),
            "{output}"
        );
        assert!(
            output.contains("HEAD") && output.contains("TAIL"),
            "{output}"
        );
        assert!(
            output.len() < 256,
            "wait budget not applied: {} bytes",
            output.len()
        );
    }
}
