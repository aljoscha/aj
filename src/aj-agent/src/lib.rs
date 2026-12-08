// The agent runtime. It drives tools through the
// [`tool::ToolDefinition`] / [`tool::ToolContext`] surface, stores what is
// durable through the session's [`store::SessionStore`], and announces
// what is in flight on its [`bus::EventBus`]. A host owns the session
// store and sends its clients both.
mod assignment;
pub mod bus;
mod code_mode;
pub mod error;
pub mod events;
mod execution;
pub mod goal;
pub mod hooks;
pub mod message;
pub mod projection;
pub mod queue;
pub mod sanitize;
pub mod store;
#[cfg(any(test, feature = "test-support"))]
pub mod test_scratch;
pub mod tool;
pub mod types;

pub use assignment::ForegroundAssignment;
pub use error::BoxError;
pub use sanitize::sanitize_terminal_output;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Mutex as StdMutex;
use std::time::{Duration, Instant};

use aj_models::ThinkingConfig;
use aj_models::provider::Provider;
use aj_models::registry::ModelInfo;
use aj_models::streaming::{AssistantMessageEvent, AssistantMessageEventStream};
use aj_models::types::{
    AssistantContent, AssistantMessage, Context, ErrorCategory, Message, SimpleStreamOptions,
    Speed, StopReason, StreamOptions, ThinkingLevel, ToolCall,
    ToolDefinition as UnifiedToolDefinition, ToolResultMessage, Usage, UserContent, UserMessage,
};

use crate::bus::{EventBus, EventSubscriptions, Listener, SubscriptionHandle};
use crate::events::{AgentEvent, AgentId, AgentSettings, SubAgentConclusion};
use crate::message::{
    AgentMessage, NotificationPresenter, TaskNotification, TaskNotificationKind, TaskOutcome,
};
use crate::projection::transcript_to_messages;
use crate::queue::{ContextHint, PendingKind, WaitingKind};
use crate::store::SessionStore;
use crate::tool::{
    ErasedToolDefinition, ExecutionMode, SpawnMode, SpawnResult, SpawnedAgent, StartedTask,
    TaskEventSink, TaskId, TaskKind, TaskNotice, TaskOutputSource, TaskRead, TaskStatus,
    ToolContext, ToolDetails, ToolOutcome,
};
use futures::StreamExt;
use std::sync::Arc;
use tokio_retry2::strategy::{ExponentialBackoff, jitter};
use tokio_util::sync::CancellationToken;

/// Derive a sub-agent's prompt-cache key from the parent session's
/// base key and the sub-agent's id.
///
/// A sub-agent carries a different prefix than the main thread (its
/// own task framing and transcript), so it must cache under a distinct
/// key to avoid colliding with the main thread's cached prefix and
/// each sibling's. We derive it from the base key rather than mint a
/// fresh one so the key stays stable across the sub-agent's own turns,
/// which is what lets its prefix cache hit.
///
/// NOTE: OpenAI's Responses API caps `prompt_cache_key` at 64 chars.
/// Session ids are short and sub-agents don't nest, so `<base>:sub:<id>`
/// stays well under the limit.
pub fn sub_agent_session_id(base: &str, agent_id: usize) -> String {
    format!("{base}:sub:{agent_id}")
}

/// Map a terminal [`TaskStatus`] onto a persisted [`TaskOutcome`].
///
/// Kind-aware because an agent run has no process exit code: the driver
/// records a failed run as `Exited(Some(1))` only to reuse the shared
/// process status rendering, but the persisted outcome must not carry a
/// fabricated code (export would otherwise render a misleading
/// "(exit 1)"). So an Agent-kind failure always maps to `Failed { code:
/// None }`, while Bash keeps the exit-code mapping. Succeeded and Killed
/// are shared.
///
/// A code on `Failed` therefore means exactly "the command ran to
/// completion and exited non-zero", which frontends read as an answer
/// rather than a broken task. A capture failure broke the task whatever
/// the exit code, so it carries none. The notification body still names the
/// code.
///
/// Only reached for terminal notifications, so `Running` should never occur.
/// We fold it into `Failed { code: None }` defensively rather than
/// panic: a stray non-terminal notification is a harmless "did not succeed",
/// not worth aborting a turn over.
fn task_outcome(kind: TaskNotificationKind, status: TaskStatus) -> TaskOutcome {
    match (kind, status) {
        (_, TaskStatus::Exited(Some(0))) => TaskOutcome::Succeeded,
        (_, TaskStatus::Killed) => TaskOutcome::Killed,
        (TaskNotificationKind::Agent | TaskNotificationKind::CodeMode, _) => {
            TaskOutcome::Failed { code: None }
        }
        (TaskNotificationKind::Bash, TaskStatus::Exited(Some(code))) => {
            TaskOutcome::Failed { code: Some(code) }
        }
        (
            TaskNotificationKind::Bash,
            TaskStatus::CaptureFailed(_) | TaskStatus::Exited(None) | TaskStatus::Running,
        ) => TaskOutcome::Failed { code: None },
    }
}

/// How long a task's driver waits between tries to save the task's end.
pub const TASK_END_SAVE_RETRIES: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
];

/// The notification the parent of background sub-agent `n` gets when the run's
/// host ended before the run did. The host that finds the run cut short
/// saves it. Its id is also the id of the run's own task notification.
/// A sub-agent number is used once per
/// session and has one background run, so the id names one notification.
pub fn interrupted_run_notice(n: usize) -> AgentMessage {
    let mut notice = AgentMessage::task_notification(TaskNotification::new(
        format!("agent {n}"),
        TaskNotificationKind::Agent,
        TaskOutcome::Failed { code: None },
        format!(
            "Background agent {n} was interrupted before it finished: the session ended \
             while it ran. It keeps its history, and the user can continue it by sending \
             it a message."
        ),
    ));
    notice.set_id(format!("agent-{n}-run-end"));
    notice
}

impl TaskNotice {
    /// The transcript message this notification is delivered as, with a fresh id.
    pub fn to_message(&self) -> AgentMessage {
        let kind = match &self.kind {
            TaskKind::Bash { .. } => TaskNotificationKind::Bash,
            TaskKind::Agent { .. } => TaskNotificationKind::Agent,
            TaskKind::CodeMode { .. } => TaskNotificationKind::CodeMode,
        };
        AgentMessage::task_notification(TaskNotification::new(
            self.label.clone(),
            kind,
            task_outcome(kind, self.status),
            self.body.trim_end().to_string(),
        ))
    }
}

#[cfg(test)]
mod task_outcome_tests {
    use super::*;

    #[test]
    fn capture_failure_maps_to_a_codeless_failure() {
        assert_eq!(
            task_outcome(
                TaskNotificationKind::Bash,
                TaskStatus::CaptureFailed(Some(0)),
            ),
            TaskOutcome::Failed { code: None }
        );
        assert_eq!(
            task_outcome(
                TaskNotificationKind::Bash,
                TaskStatus::CaptureFailed(Some(7)),
            ),
            TaskOutcome::Failed { code: None }
        );
    }
}

/// One-shot session seed applied at construction time: the resumed
/// transcript, the fully-assembled system prompt, and the sub-agent
/// counter floor derived from sub-agent subtrees already persisted
/// on the session's log. Passed to [`Agent::seed_session`].
#[derive(Debug, Default)]
pub struct AgentSeed {
    /// Replaces the agent's in-memory transcript. On resume the host
    /// reads the stored messages of the agent's thread and passes them, so
    /// the next turn sees them. Empty for a fresh session.
    pub transcript: Vec<AgentMessage>,
    /// The fully-assembled system prompt for the session: either
    /// reused verbatim from the log (cache-warm resume) or freshly
    /// assembled by the host. Inference reads it directly. `None`
    /// leaves the agent's prompt at its default, the empty string.
    /// The seed passes `None` only for a fresh agent that the host
    /// will prompt later.
    pub assembled_system_prompt: Option<String>,
    /// Floor for sub-agent ids: subsequently minted ids are
    /// strictly greater than this value, so freshly spawned
    /// sub-agents never collide with subtrees already persisted in
    /// the log. `0` for a fresh session.
    pub sub_agent_counter: usize,
    /// Committed JavaScript values from this agent's selected log ancestry,
    /// independent of the compacted model transcript.
    pub code_mode_store: BTreeMap<String, serde_json::Value>,
}

type RunNotification = Arc<dyn Fn(&SubAgentOutcome) -> AgentMessage + Send + Sync>;

/// A sub-agent's single-turn result, returned by [`Agent::run_single_turn`]
/// and delivered to the parent.
///
/// A hard failure is an `Err` from `run_single_turn`, not a variant here, so
/// `conclusion` is only ever `Completed` or `Truncated`. The spawn paths map
/// the `Err` to [`SubAgentConclusion::Failed`] when they store the run's
/// end.
#[derive(Clone, Debug)]
pub struct SubAgentOutcome {
    /// The child's final assistant text.
    pub text: String,
    /// Whether the report is complete or a token-cap `Truncated` partial.
    pub conclusion: SubAgentConclusion,
}

/// Note appended to a truncated sub-agent's report before it is delivered
/// to the parent, so the model treats the token-capped text as incomplete
/// rather than as the final answer.
pub const SUBAGENT_TRUNCATION_NOTE: &str = "[note: the sub-agent's report was \
    truncated at the model's token limit and may be incomplete.]";

/// The report text delivered to the parent model for a concluded run. A
/// `Truncated` report is annotated with [`SUBAGENT_TRUNCATION_NOTE`] so the
/// model treats the token-capped text as incomplete rather than final.
/// Every other conclusion is delivered verbatim. Shared by the blocking
/// `agent` tool result and the background task notification so the two stay
/// in sync. The box's own report is always the raw text. This only shapes
/// the model-facing copy.
pub fn delivered_report(conclusion: SubAgentConclusion, report: &str) -> String {
    match conclusion {
        SubAgentConclusion::Truncated => format!("{report}\n\n{SUBAGENT_TRUNCATION_NOTE}"),
        SubAgentConclusion::Completed | SubAgentConclusion::Failed => report.to_string(),
    }
}

pub struct Agent {
    notification_presenter: NotificationPresenter,
    /// The fully-assembled system prompt of this agent.
    /// Populated by [`Agent::seed_session`] (resume path or fresh
    /// assembly) before any turn runs. Inference reads it directly.
    /// Defaults to the empty string, which every provider tolerates
    /// (none sends an empty system block or errors), so an unseeded
    /// agent degrades to a promptless turn rather than panicking.
    assembled_system_prompt: String,
    tool_definitions: HashMap<String, ErasedToolDefinition>,
    tools: Vec<UnifiedToolDefinition>,
    /// Explicitly configured children retain their supplied tool names as a
    /// capability ceiling across bundle swaps. Normal agents have no ceiling.
    allowed_tool_names: Option<HashSet<String>>,
    /// The exclusion list handed to [`Agent::with_provider`], forwarded
    /// verbatim to agents spawned from here. Nothing filters by it: a
    /// child's catalog is a clone of this agent's, so the restriction is
    /// already baked in. It is therefore a construction-time value that
    /// can lag `tools` once the catalog is re-stamped mid-session.
    disabled_tools: Vec<String>,
    /// Unified provider handle used by the inference loop. Supplied
    /// directly by [`Agent::with_provider`] / [`Agent::set_provider`].
    /// The inference loop only ever reaches for this field; sub-agents
    /// inherit the same handle through [`SessionContextWrapper`].
    provider: Arc<dyn Provider>,
    /// Identity / capability metadata stamped onto the [`Context`]
    /// passed to [`Provider::stream_simple`]. Resolved against the
    /// model registry (or synthesised by a `LegacyProviderAdapter`
    /// wrap on the scripted path) and passed in alongside the
    /// provider handle at construction.
    model_info: Arc<ModelInfo>,
    /// Base [`StreamOptions`] applied to every inference call. Carries
    /// the resolved api key, per-call HTTP headers (e.g. an
    /// `anthropic-beta` line for the fast-mode beta), session
    /// correlation id, etc. The agent layers per-turn reasoning on
    /// top inside `run_inference_streaming`; everything else flows
    /// through verbatim.
    stream_options: StreamOptions,
    session_state: SessionState,
    default_thinking: Option<ThinkingConfig>,
    /// Inference speed mode reported on sub-agent spawn events and
    /// inherited by spawned sub-agents. The speed's wire effect
    /// (provider-specific headers) is baked into `stream_options` by
    /// the binary; this field only tracks the user-facing knob.
    /// `None` means standard.
    speed: Option<Speed>,
    /// Identifier used on every event emitted by this agent. The
    /// top-level instance constructed by the binary keeps the
    /// default [`AgentId::Main`]; sub-agents created via
    /// [`SessionContextWrapper::spawn_agent`] override this so
    /// listeners can route nested transcripts.
    agent_id: AgentId,
    /// Internal event bus. What the agent has in flight is announced
    /// here as an [`AgentEvent`]. An announcement stores nothing, and
    /// nothing that is stored is announced.
    bus: EventBus,
    /// Where this agent stores what is durable, before it holds it.
    store: Arc<dyn SessionStore>,
    /// Cancellation token for the in-flight turn. The agent does not
    /// fire it: the binary installs a fresh token per turn (via
    /// [`Agent::prompt`] and friends) and calls `cancel()` from a
    /// different code path to abort the turn. The agent observes it at
    /// the streaming and tool checkpoints and surfaces it to tools
    /// through [`ToolContext::cancellation`] so a tool can `select!`
    /// against `ctx.cancellation()`. Sub-agents inherit a child token
    /// derived from this one so a single `cancel()` reaches the whole
    /// hierarchy.
    cancellation: CancellationToken,
    /// In-memory transcript: every [`AgentMessage`] this agent has
    /// seen, in append order. The binary owns the on-disk log, resumes
    /// it on startup, and seeds the transcript via
    /// [`Agent::seed_session`] before the first turn.
    transcript: Vec<AgentMessage>,
    /// Optional hook fired before every tool call. Set via
    /// [`Agent::set_before_tool_call`]; `None` means "skip the
    /// hook" — the tool's own `execute` runs unconditionally with
    /// the model-supplied arguments.
    before_tool_call: Option<hooks::BeforeToolCallHook>,
    /// Optional hook fired after every tool call returns. Set via
    /// [`Agent::set_after_tool_call`]; can rewrite the outcome's
    /// `content`, `details`, or `is_error` before the bus event
    /// and the wire projection fire.
    after_tool_call: Option<hooks::AfterToolCallHook>,
    /// Optional hook consulted after every round finishes
    /// its tool batch. Set via [`Agent::set_should_stop_after_round`];
    /// returning `true` ends the turn without a follow-up inference.
    should_stop_after_round: Option<hooks::ShouldStopAfterRoundHook>,
    /// Application-owned work at the paused continuation boundary.
    /// Not inherited by sub-agents.
    before_continuation: Option<hooks::BeforeContinuationHook>,
    /// Defense-in-depth gate for the `image_block` config flag.
    /// When `true`, [`aj_models::transform::block_user_images`] is
    /// applied to the wire-bound message vector before it reaches
    /// the provider so the model never receives image bytes,
    /// regardless of its declared vision capability. The on-disk
    /// transcript is unaffected; flipping this back to `false`
    /// later in the same thread restores image visibility for
    /// future turns. Set via [`Agent::set_block_images`].
    block_images: bool,
    /// Shared registry into which this agent inserts each sub-agent it
    /// spawns, keyed by `Sub(n)` index, so the handle outlives the
    /// initial `agent` tool call. Default-empty; the binary injects a
    /// shared instance onto the main agent via
    /// [`Agent::set_sub_agent_registry`]. Sub-agents never read it
    /// (they can't spawn), and one-shot callers leave it empty.
    sub_agent_registry: SubAgentRegistry,
    /// Present only while this child's foreground caller owns its assignment.
    assignment: Option<Arc<ForegroundAssignment>>,
    /// How an open run reports when no live tool call consumes its outcome.
    run_notification: Option<RunNotification>,
    /// Immutable outcome committed for this run. A cancelled caller reads it
    /// after joining a continuation that may have committed during the cancel.
    committed_report: Option<SubAgentOutcome>,
    /// The session's registry of background tasks, which this agent and
    /// its sub-agents start theirs in. The host holds a clone to observe
    /// and kill tasks.
    task_registry: TaskRegistry,
    /// Main-only application capability, absent in standalone/print execution.
    goal_control: Option<goal::GoalControl>,
    goal_admission: Option<goal::GoalAdmission>,
    inference_goal_revision: u64,
    /// Context the host wants read before the next inference (see
    /// [`ContextHint`]).
    context: ContextHint,
    /// Maximum number of tool calls this agent runs concurrently within
    /// one round (see [`max_tool_concurrency`]). Read once at
    /// construction so a turn never re-reads the environment.
    max_tool_concurrency: usize,
    code_mode_requested: bool,
    code_mode: Option<code_mode::CodeMode>,
    code_mode_store: Arc<StdMutex<code_mode::Store>>,
    tool_access: Arc<tokio::sync::RwLock<()>>,
    tool_slots: Arc<tokio::sync::Semaphore>,
    /// Terminal assistant message of the most recent inference
    /// (success, error, or abort). Retained so the host can classify
    /// the just-finished turn — context overflow, occupancy — without
    /// re-reading the log. See [`Agent::last_assistant`]. `None` before
    /// the first turn; meaningless after a [`Agent::reseed_transcript`]
    /// until the next turn runs, so the host reads it only right after
    /// driving a turn.
    last_assistant: Option<AssistantMessage>,
}

impl Agent {
    /// Build an agent off a unified [`Provider`] handle.
    ///
    /// `model_info` is the registry-resolved metadata the agent
    /// stamps onto the [`Context`] passed to
    /// [`Provider::stream_simple`]; `stream_options` carries the
    /// resolved API key, per-call HTTP headers (`anthropic-beta`
    /// values, etc.), session id, and any other knobs the binary
    /// pre-computed at startup.
    ///
    /// Sub-agents spawned by this agent inherit the same `provider`,
    /// `model_info`, and `stream_options` so the whole hierarchy talks
    /// to the same backend.
    ///
    /// `working_directory` roots the tools' filesystem view and is
    /// the only piece of host environment the runtime keeps. The
    /// host assembles the system prompt and seeds it via
    /// [`Agent::seed_session`].
    ///
    /// `store` is the session's store. The agent, and every sub-agent it
    /// spawns, holds a message only after the store has committed it.
    /// `task_registry` is the session's: the agent threads a clone into
    /// every tool call and every sub-agent, so the tasks they start land
    /// in the one map the host observes.
    #[allow(clippy::too_many_arguments)]
    pub fn with_provider(
        working_directory: PathBuf,
        tools: Vec<ErasedToolDefinition>,
        disabled_tools: Vec<String>,
        provider: Arc<dyn Provider>,
        model_info: Arc<ModelInfo>,
        stream_options: StreamOptions,
        default_thinking: Option<ThinkingConfig>,
        store: Arc<dyn SessionStore>,
        task_registry: TaskRegistry,
    ) -> Self {
        // Project the runtime tool definitions onto the wire-level
        // shape the provider consumes (the runtime type carries the
        // execution closure the provider has no use for).
        let api_tools: Vec<UnifiedToolDefinition> = tools
            .iter()
            .map(|tool_def| tool_def.for_provider(provider.as_ref()))
            .collect();

        // Convert ErasedToolDefinition to HashMap for lookup
        let tool_definitions: HashMap<String, ErasedToolDefinition> = tools
            .into_iter()
            .map(|tool_def| (tool_def.name.clone(), tool_def))
            .collect();

        let session_state = SessionState::new(working_directory);
        let concurrency = max_tool_concurrency();

        Self {
            notification_presenter: TaskNotification::as_stored,
            assembled_system_prompt: String::new(),
            tool_definitions,
            tools: api_tools,
            allowed_tool_names: None,
            disabled_tools,
            provider,
            model_info,
            stream_options,
            session_state,
            default_thinking,
            speed: None,
            agent_id: AgentId::Main,
            bus: EventBus::new(),
            store,
            cancellation: CancellationToken::new(),
            transcript: Vec::new(),
            before_tool_call: None,
            after_tool_call: None,
            should_stop_after_round: None,
            before_continuation: None,
            block_images: false,
            sub_agent_registry: SubAgentRegistry::default(),
            assignment: None,
            run_notification: None,
            committed_report: None,
            task_registry,
            goal_control: None,
            goal_admission: None,
            inference_goal_revision: 0,
            context: ContextHint::default(),
            max_tool_concurrency: concurrency,
            code_mode_requested: false,
            code_mode: None,
            code_mode_store: Arc::default(),
            tool_access: Arc::new(tokio::sync::RwLock::new(())),
            tool_slots: Arc::new(tokio::sync::Semaphore::new(concurrency)),
            last_assistant: None,
        }
    }

    /// Override this agent's [`AgentId`] before driving any turns.
    ///
    /// Used by [`SessionContextWrapper::spawn_agent`] when
    /// constructing a sub-agent so the events it emits carry the
    /// correct [`AgentId::Sub`] tag. Top-level instances built by
    /// the binary keep the default [`AgentId::Main`] and never
    /// call this.
    pub fn set_agent_id(&mut self, id: AgentId) {
        self.agent_id = id;
    }

    /// Replace this agent's event bus.
    ///
    /// Used by [`SessionContextWrapper::spawn_agent`] to make a
    /// sub-agent share the parent's bus: every event the child emits
    /// then reaches every listener registered on the parent, tagged by
    /// the child's [`AgentId::Sub`]. Must be called before any turn runs;
    /// subscriptions registered on the bus that's about to be
    /// replaced are silently dropped.
    fn set_bus(&mut self, bus: EventBus) {
        self.bus = bus;
    }

    /// Replace this agent's cancellation token.
    ///
    /// Used by [`SessionContextWrapper::spawn_agent`] to make a
    /// sub-agent inherit a child token derived from the parent's
    /// token, and by
    /// [`Agent::prompt`] / [`Agent::continue_turn`] /
    /// [`Agent::run_single_turn`] to install the per-turn token the
    /// binary owns and can `cancel()` from a different code path
    /// (e.g. the TUI's Ctrl+C handler) without locking the agent.
    ///
    /// Idempotent. Must be called before the turn (or sub-agent
    /// turn) starts; in-flight inferences continue with the token
    /// they captured at the top of [`Self::execute_turn`].
    pub fn set_cancellation(&mut self, token: CancellationToken) {
        self.cancellation = token;
    }

    /// Replace the environment overlay for this session's tool subshells.
    ///
    /// An empty map means no overlay. Spawned sub-agents share this carrier,
    /// so updates reach their subsequent tool calls too. Already spawned
    /// processes keep their environment. Callers must keep edits between turns.
    pub fn set_session_env(&mut self, session_env: BTreeMap<String, String>) {
        self.session_state.set_session_env(session_env);
    }

    /// Toggle the defense-in-depth `image_block` gate.
    ///
    /// When `true`, [`aj_models::transform::block_user_images`] is
    /// applied to the wire-bound message vector before every
    /// inference so [`aj_models::types::UserContent::Image`] blocks
    /// are replaced with a placeholder text block. The on-disk
    /// transcript is not touched, so flipping back to `false`
    /// later in the same thread restores image visibility for
    /// future turns. Sub-agents inherit the parent's value at
    /// spawn time.
    pub fn set_block_images(&mut self, block: bool) {
        self.block_images = block;
    }

    /// Select model presentation independently of the executable tool catalog.
    /// New children inherit it. Stored messages and UI text are unchanged.
    pub fn set_notification_presenter(&mut self, present: NotificationPresenter) {
        self.notification_presenter = present;
    }

    /// The policy used for notifications in this agent's model context.
    pub fn notification_presenter(&self) -> NotificationPresenter {
        self.notification_presenter
    }

    /// What this agent's sub-agents are built with (see
    /// [`SubAgentBuilder`]).
    pub fn sub_agent_builder(&self) -> SubAgentBuilder {
        SubAgentBuilder {
            notification_presenter: self.notification_presenter,
            session_state: self.session_state.clone(),
            bus: self.bus.clone(),
            store: Arc::clone(&self.store),
            task_registry: self.task_registry.clone(),
        }
    }

    /// Inject the shared sub-agent registry.
    ///
    /// The binary calls this on the main agent so the agent and the
    /// binary share one map: the agent inserts each sub-agent on spawn
    /// (see [`SessionContextWrapper::spawn_agent`]) and the binary
    /// resolves handles to drive continuations. Sub-agents never need
    /// one set — they can't spawn.
    pub fn set_sub_agent_registry(&mut self, registry: SubAgentRegistry) {
        self.sub_agent_registry = registry;
    }

    /// The slot a host sets this agent's [`ContextHint`] through.
    pub fn context_hint(&self) -> ContextHint {
        self.context.clone()
    }

    /// Subscribe an async listener to the agent's internal event
    /// bus.
    ///
    /// Returns a [`SubscriptionHandle`] whose drop removes the
    /// listener. Listeners are awaited inline in registration
    /// order. See [`EventBus::subscribe`] for the full protocol.
    pub fn subscribe(&self, listener: Listener) -> SubscriptionHandle {
        self.bus.subscribe(listener)
    }

    /// Announce one event on the agent's bus.
    ///
    /// Lets the host drive out-of-band lifecycle events that the agent
    /// loop itself doesn't produce, such as compaction progress and the
    /// end of a compaction that wrote nothing. The event is announced and
    /// nothing is stored for it. Listeners are awaited inline, exactly
    /// like the agent's own emits, so the event reaches the session's
    /// stream in order.
    pub async fn emit_event(&self, event: AgentEvent) {
        self.bus.emit(event).await;
    }

    /// Take up a task an earlier process of this session recorded, under
    /// the id it has. The plumbing is what
    /// [`ToolContext::start_background_task`] hands a tool, and the caller
    /// spawns the driver through it in the same way. `None` when the task
    /// registry already tracks that id.
    pub fn resume_background_task(
        &self,
        id: TaskId,
        owner: AgentId,
        call_id: String,
        kind: TaskKind,
        label: String,
        running_for: Duration,
        output: Arc<dyn TaskOutputSource>,
    ) -> Option<StartedTask> {
        let (cancel, driver) = self.task_registry.resume_driver(
            id,
            owner,
            call_id.clone(),
            kind,
            label.clone(),
            running_for,
            output,
        )?;
        let events = TaskEventSink::new(
            self.bus.clone(),
            self.task_registry.clone(),
            owner,
            id,
            call_id,
            label,
        );
        Some(StartedTask {
            id,
            cancel,
            events,
            driver,
        })
    }

    /// Return a cloneable subscription-only handle for this agent's event bus.
    pub fn event_subscriptions(&self) -> EventSubscriptions {
        self.bus.subscriptions()
    }

    pub fn accumulated_usage(&self) -> Usage {
        self.session_state.accumulated_usage()
    }

    /// Fold spend into this agent's usage: what a response reported, or
    /// what the summarizer of a committed checkpoint cost. A failed or
    /// canceled compaction accounts nothing.
    ///
    /// Nothing is announced. The spend is in the entry that reports it,
    /// and a reader sums entries. It does not await, so the step that
    /// commits a checkpoint can call it while it holds the log.
    pub fn account_usage(&mut self, delta: &Usage) {
        self.session_state.account_usage(delta);
    }

    /// Rebuild the lifetime of a foreground assignment whose caller was lost.
    /// The final response releases this gate after committing its report.
    /// A host that ends the run without a response releases it after that commit.
    /// Install only while constructing a restored agent, before any turn runs.
    pub fn restore_foreground_assignment(&mut self) -> Arc<ForegroundAssignment> {
        let assignment = ForegroundAssignment::restored();
        self.assignment = Some(Arc::clone(&assignment));
        assignment
    }

    /// Borrow the agent's in-memory transcript. The binary uses
    /// this on shutdown to decide whether to print the resume hint
    /// (only when the agent observed at least one message) and on
    /// each loop iteration to decide whether to ask for input
    /// (depending on whether the last message is from the
    /// assistant).
    pub fn messages(&self) -> &[AgentMessage] {
        &self.transcript
    }

    /// This agent's identity on the event bus (`Main` or `Sub(n)`).
    ///
    /// Hosts use it to stamp out-of-band events they emit on the
    /// agent's behalf (e.g. a turn-driver notice) with the same
    /// `agent_id` the agent's own events carry, so the renderer routes
    /// them to the right transcript.
    pub fn agent_id(&self) -> AgentId {
        self.agent_id
    }

    /// The terminal assistant message of the most recent inference
    /// (success, error, or abort), or `None` before the first turn.
    ///
    /// Retained so the host's post-turn policy can classify the turn it
    /// just drove — context overflow via
    /// [`aj_models::errors::is_context_overflow`], occupancy via
    /// `usage` — without re-reading the log. An error/overflow turn's
    /// assistant message is *not* pushed onto the transcript (only
    /// aborts are), so this is the only in-memory handle on it.
    ///
    /// NOTE: reflects the most recent inference only. Its value is
    /// meaningless after a [`Agent::reseed_transcript`] until the next
    /// turn runs; callers read it solely right after driving a turn.
    pub fn last_assistant(&self) -> Option<&AssistantMessage> {
        self.last_assistant.as_ref()
    }

    /// Apply a session seed: replace the transcript, set the
    /// assembled system prompt (a `None` prompt leaves the field
    /// unset), and seed the sub-agent counter so subsequent
    /// [`SessionState::next_sub_agent_id`] calls mint ids strictly
    /// greater than the seeded floor.
    ///
    /// Contract: call at most once, on a freshly constructed agent,
    /// before it is shared or drives its first turn.
    pub fn seed_session(&mut self, seed: AgentSeed) {
        self.transcript = seed.transcript;
        self.code_mode_store = Arc::new(StdMutex::new(code_mode::Store::new(seed.code_mode_store)));
        if let Some(prompt) = seed.assembled_system_prompt {
            self.assembled_system_prompt = prompt;
        }
        self.session_state
            .seed_sub_agent_counter(seed.sub_agent_counter);
    }

    /// Replace the in-memory transcript wholesale. Contract: call only
    /// while no turn is in flight, or from a [`hooks::BeforeContinuationHook`]
    /// while the turn is paused with its entire tool batch recorded. Used by
    /// host-driven compaction to install the reduced post-compaction
    /// projection; the durable form is the session log's
    /// compaction entry, from which an identical transcript is
    /// reconstructed on resume. The assembled system prompt and
    /// sub-agent counter are untouched.
    pub fn reseed_transcript(&mut self, transcript: Vec<AgentMessage>) {
        self.transcript = transcript;
    }

    /// Set what this agent's operations have reported as usage so far, as
    /// the session's store sums it. Contract as
    /// [`Self::reseed_transcript`]: no turn in flight.
    ///
    /// An agent built for a stored thread starts from the thread's
    /// total, so [`Self::accumulated_usage`] is what a reading of the
    /// store sums.
    pub fn seed_usage(&mut self, usage: Usage) {
        self.session_state.lock().accumulated_usage = usage;
    }

    /// Shut the live JavaScript evaluator down. The committed values stay,
    /// and the next turn that needs an evaluator builds one from them. Call
    /// only after the host has established that no turn or task is live.
    ///
    /// On an error the evaluator is gone all the same, and the agent is
    /// as usable as after a success.
    pub async fn shutdown_code_mode(&mut self) -> Result<(), BoxError> {
        if let Some(mode) = self.code_mode.take() {
            mode.shutdown().await?;
        }
        Ok(())
    }

    /// Replace JavaScript state with a branch's committed values:
    /// [`Self::shutdown_code_mode`], then [`Self::set_code_mode_store`].
    pub async fn reset_code_mode(
        &mut self,
        store: BTreeMap<String, serde_json::Value>,
    ) -> Result<(), BoxError> {
        self.shutdown_code_mode().await?;
        self.set_code_mode_store(store);
        Ok(())
    }

    /// Replace the committed JavaScript values with `store`, a branch's.
    /// For an agent without a live evaluator (see
    /// [`Self::shutdown_code_mode`]). Cannot fail.
    pub fn set_code_mode_store(&mut self, store: BTreeMap<String, serde_json::Value>) {
        debug_assert!(
            self.code_mode.is_none(),
            "the evaluator holds the old values"
        );
        self.code_mode_store = Arc::new(StdMutex::new(code_mode::Store::new(store)));
    }

    /// Install a hook fired before every tool call, replacing any
    /// previous hook. Passing the closure inside `Some(...)` enables
    /// the hook; passing `None` clears it. See
    /// [`hooks::BeforeToolCallHook`] for the contract and
    /// [`hooks::BeforeToolCallOutcome`] for the supported decisions
    /// (proceed with mutated args, or short-circuit the call with a
    /// pre-baked outcome).
    pub fn set_before_tool_call(&mut self, hook: Option<hooks::BeforeToolCallHook>) {
        self.before_tool_call = hook;
    }

    /// Install a hook fired after every tool call returns, replacing
    /// any previous hook. The hook may mutate the [`ToolOutcome`] in
    /// place before [`crate::events::AgentEvent::ToolExecutionEnd`]
    /// fires and the wire `tool_result` block is built. See
    /// [`hooks::AfterToolCallHook`] for the contract; typical use is
    /// redaction, auto-truncation, or rewriting `is_error`.
    pub fn set_after_tool_call(&mut self, hook: Option<hooks::AfterToolCallHook>) {
        self.after_tool_call = hook;
    }

    /// Install a hook consulted after each round completes
    /// its tool batch, replacing any previous hook. Returning `true`
    /// short-circuits the turn — the agent emits no follow-up
    /// inference and returns control to the caller. Use case:
    /// context-window guards, per-turn budget enforcement.
    pub fn set_should_stop_after_round(&mut self, hook: Option<hooks::ShouldStopAfterRoundHook>) {
        self.should_stop_after_round = hook;
    }

    /// Install application work before the next tool-continuation request.
    /// The hook is not inherited by sub-agents. Hosts replace it when
    /// configuring a turn, and pass `None` to disable it.
    pub fn set_before_continuation(&mut self, hook: Option<hooks::BeforeContinuationHook>) {
        self.before_continuation = hook;
    }

    /// Enable explicit waiting when the host can wake this Main agent on input.
    /// The capability is not inherited by sub-agents.
    pub fn enable_wait(&mut self) {
        self.session_state.lock().wait_enabled = true;
    }

    /// Borrow the assembled system prompt. Empty until
    /// [`Agent::seed_session`] supplies one.
    pub fn assembled_system_prompt(&self) -> &str {
        &self.assembled_system_prompt
    }

    /// Run a single, bus-silent completion against the agent's provider
    /// and return the whole assistant message. Does not touch the
    /// transcript and emits no events. Honors `cancel`.
    ///
    /// Used for out-of-band model calls — today, generating a
    /// compaction summary. `max_tokens` caps the response;
    /// `system_prompt` and the single user `text` define the request.
    ///
    /// A successful call returns the message with the usage its provider
    /// priced, and accounting for it is the caller's job: an out-of-band
    /// call's spend belongs to whoever made the call, and only the
    /// caller knows where it should land.
    ///
    /// The abort and error exits return a [`TurnError`] and drop the
    /// message, so the spend of a cancelled or failed call reaches
    /// nobody. Those partials are priced by their adapter and the tokens
    /// were billed, so this is a known hole rather than an absence of
    /// spend, and closing it needs somewhere durable to put a failure's
    /// usage.
    pub async fn complete_oneshot(
        &self,
        system_prompt: &str,
        text: String,
        max_tokens: u64,
        cancel: CancellationToken,
    ) -> Result<AssistantMessage, TurnError> {
        let context = Context {
            system_prompt: Some(system_prompt.to_string()),
            messages: vec![Message::User(UserMessage::text(text))],
            tools: Vec::new(),
        };

        // Cap output at `max_tokens` and use the supplied cancel token.
        // `max_tokens` is the *answer* budget; the Anthropic adapter
        // sizes the wire request to fit the thinking budget on top, so a
        // summarizer that inherits the session's thinking level keeps its
        // whole cap for the summary text.
        let mut base = self.stream_options.clone();
        base.cancel = Some(cancel);
        base.max_tokens = Some(max_tokens);
        let options = SimpleStreamOptions {
            base,
            reasoning: thinking_config_to_level(self.default_thinking.as_ref()),
        };

        let mut stream = self
            .provider
            .stream_simple(&self.model_info, &context, &options);
        // Poll to drive the producer, then take the canonical final
        // message.
        while stream.next().await.is_some() {}
        let message = stream.result().await;

        match message.stop_reason {
            StopReason::Aborted => Err(TurnError::Aborted),
            StopReason::Error => {
                let detail = message
                    .error
                    .map(|e| e.message)
                    .unwrap_or_else(|| "summary generation failed".to_string());
                Err(TurnError::Recoverable(detail.into()))
            }
            _ => Ok(message),
        }
    }

    /// Borrow the registry-resolved [`ModelInfo`] this agent is
    /// currently running against.
    ///
    /// The TUI footer renders `id @ base_url` off this handle so the
    /// scripted and real-provider paths render identically. The
    /// `--scripted` flag synthesises a minimal [`ModelInfo`] inline;
    /// real providers see the registry entry the binary plucked out
    /// at startup.
    ///
    /// [`ModelRegistry`]: aj_models::registry::ModelRegistry
    pub fn model_info(&self) -> Arc<ModelInfo> {
        Arc::clone(&self.model_info)
    }

    /// The prompt-cache key on the agent's current [`StreamOptions`],
    /// if any. Providers that key prompt caching on a session id stamp
    /// it onto each request from here. The main agent carries the bare
    /// session id; a sub-agent carries an id scoped to it (see
    /// [`sub_agent_session_id`]).
    pub fn session_id(&self) -> Option<&str> {
        self.stream_options.session_id.as_deref()
    }

    /// Replace the provider handle, model metadata, and per-call
    /// [`StreamOptions`] mid-session.
    ///
    /// Used by the interactive model selector to swap to a fresh
    /// registry entry without restarting the session. Takes effect on
    /// the next inference; in-flight turns keep their old handle,
    /// sub-agents spawned after the call see the new one.
    pub fn set_provider(
        &mut self,
        provider: Arc<dyn Provider>,
        model_info: Arc<ModelInfo>,
        stream_options: StreamOptions,
    ) {
        self.provider = provider;
        self.model_info = model_info;
        self.stream_options = stream_options;
    }

    /// Names of the tools currently advertised to the model, in the order
    /// they are sent.
    pub fn tool_names(&self) -> Vec<&str> {
        self.tools.iter().map(|tool| tool.name.as_str()).collect()
    }

    /// Replace the complete active tool catalog mid-session.
    ///
    /// The provider-facing definitions and executable lookup are rebuilt
    /// together so a model switch cannot advertise stale tools or execute a
    /// tool that is no longer visible to the model.
    /// Explicitly configured children intersect this catalog with their original
    /// tool names, preserving their capability ceiling across bundle swaps.
    pub fn set_tools(&mut self, mut tools: Vec<ErasedToolDefinition>) {
        if let Some(allowed) = &self.allowed_tool_names {
            tools.retain(|tool| allowed.contains(&tool.name));
        }
        self.tools = tools
            .iter()
            .map(|tool| tool.for_provider(self.provider.as_ref()))
            .collect();
        self.tool_definitions = tools
            .into_iter()
            .map(|tool| (tool.name.clone(), tool))
            .collect();
    }

    /// Borrow the agent's current default thinking configuration.
    ///
    /// `None` means "no extended thinking". The selector overlays in
    /// the new TUI read this to highlight the active level when
    /// opening; the binary passes it into the footer for the
    /// startup banner.
    pub fn default_thinking(&self) -> Option<ThinkingConfig> {
        self.default_thinking.clone()
    }

    /// Replace the agent's default thinking configuration mid-
    /// session.
    ///
    /// Used by the interactive thinking-effort selector to retune the
    /// thinking effort without restarting the session. Takes
    /// effect on the next inference; in-flight turns continue with
    /// whatever they were already configured for.
    pub fn set_default_thinking(&mut self, level: Option<ThinkingConfig>) {
        self.default_thinking = level;
    }

    /// Request Code Mode for eligible models. Ineligible selections use ordinary
    /// tools silently.
    pub fn set_code_mode(&mut self, enabled: bool) {
        self.code_mode_requested = enabled;
    }

    async fn prepare_code_mode(&mut self) -> Result<(), TurnError> {
        self.check_code_mode_store()?;
        if self.code_mode_requested && code_mode::eligible(&self.model_info, self.provider.as_ref())
        {
            let runner = self.tool_runner();
            if let Some(mode) = &self.code_mode {
                mode.refresh(runner);
            } else {
                self.code_mode = Some(code_mode::CodeMode::new(
                    runner,
                    Arc::clone(&self.code_mode_store),
                ));
            }
            self.tools = code_mode::catalog(&self.tool_definitions);
        } else {
            if let Some(mode) = self.code_mode.take() {
                mode.interrupt().await.map_err(TurnError::Fatal)?;
                mode.shutdown().await.map_err(TurnError::Fatal)?;
                self.bus
                    .emit(AgentEvent::Notice {
                        agent_id: self.agent_id,
                        text: "Code Mode disabled. Its open cells were cancelled.".into(),
                    })
                    .await;
            }
            self.tools = self
                .tool_definitions
                .values()
                .filter(|_| self.model_info.supports_tools)
                .map(|tool| tool.for_provider(self.provider.as_ref()))
                .collect();
            self.tools.sort_by(|a, b| a.name.cmp(&b.name));
        }
        Ok(())
    }

    /// Set the requested inference speed for subsequent calls and child inheritance.
    /// Providers resolve unsupported modes against their own model capabilities.
    pub fn set_speed(&mut self, speed: Option<Speed>) {
        self.stream_options.speed = speed.clone();
        self.speed = speed;
    }

    /// Append `message` as a user-role text input to the transcript
    /// and run a turn against it.
    ///
    /// Stores the user message before driving the round loop. The round loop runs one inference,
    /// processes any tool calls the assistant emits (each with its
    /// own [`AgentEvent::ToolExecutionStart`] /
    /// [`AgentEvent::ToolExecutionEnd`] bracket), and loops until
    /// the assistant responds without tool calls.
    ///
    /// The whole call is bracketed by [`AgentEvent::AgentStart`] /
    /// [`AgentEvent::AgentEnd`] events tagged with this agent's id
    /// so listeners can scope nested transcripts.
    ///
    /// `cancel` is the per-turn [`CancellationToken`] the binary
    /// fires from a different code path (e.g. Ctrl+C in the TUI)
    /// to abort the in-flight turn. On cancellation `prompt`
    /// stores a synthetic
    /// `AssistantMessage { stop_reason: Aborted, ... }`
    /// — plus `is_error: true` tool results for any
    /// in-flight tool calls — and returns
    /// [`TurnError::Aborted`]; the transcript is left internally
    /// consistent so subsequent prompts work without manual repair.
    /// Callers that don't need cancellation pass
    /// [`CancellationToken::new()`] (a fresh token that's never
    /// fired).
    pub async fn prompt(
        &mut self,
        message: String,
        cancel: CancellationToken,
    ) -> Result<(), TurnError> {
        self.cancellation = cancel;
        let prompt = AgentMessage::wire(Message::User(UserMessage::text(message)));
        self.run_top_level_turn(Some(prompt), None).await
    }

    /// Run a normal turn with host context instead of user-authored input.
    /// An optional notice is shown in the transcript but not sent to the model.
    pub async fn prompt_context(
        &mut self,
        text: String,
        notice: Option<String>,
        cancel: CancellationToken,
    ) -> Result<(), TurnError> {
        self.cancellation = cancel;
        let context = AgentMessage::internal_context_with_notice(text, notice);
        self.run_top_level_turn(Some(context), None).await
    }

    /// Install the main-agent application capability. It is never inherited.
    /// Admission captures ownership and a context revision before each inference.
    /// Tools carry that revision so user changes can invalidate stale mutations.
    pub fn set_goal_control(&mut self, control: goal::GoalControl, admission: goal::GoalAdmission) {
        self.goal_control = Some(control);
        self.goal_admission = Some(admission);
    }

    /// Settle goal accounting and admit Main inference, including host-driven
    /// compaction. Call before starting provider work, without holding the log.
    /// This does not drain context or authorize pursuit of a stopped goal.
    pub async fn admit_goal_inference(
        &mut self,
        cancel: CancellationToken,
    ) -> Result<(), TurnError> {
        if self.agent_id == AgentId::Main
            && let Some(admit) = &self.goal_admission
        {
            self.inference_goal_revision = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(TurnError::Aborted),
                result = admit(cancel.clone()) => result.map_err(|err| TurnError::Fatal(Box::new(err)))?,
            };
        }
        Ok(())
    }

    /// Like [`Agent::prompt`], but the user message carries explicit
    /// content blocks — used to attach images (and `<file>`-wrapped
    /// text) alongside the prompt, e.g. from CLI `@file` arguments.
    /// `content` must be non-empty; an empty vector produces a user
    /// message the provider rejects.
    ///
    /// `stored`, when given, is sent once the prompt is committed as a
    /// message, which is when a caller that accepts it on behalf of a user
    /// may say so. It is dropped unsent when the turn fails before that,
    /// and nothing of the prompt is stored then.
    pub async fn prompt_with_content(
        &mut self,
        content: Vec<UserContent>,
        cancel: CancellationToken,
        stored: Option<tokio::sync::oneshot::Sender<()>>,
    ) -> Result<(), TurnError> {
        self.cancellation = cancel;
        let prompt = AgentMessage::wire(Message::User(UserMessage::new(content)));
        self.run_top_level_turn(Some(prompt), stored).await
    }

    /// Wake the agent on what waits for it in its store: task
    /// notifications and pending input (steering / follow-up), which is how a
    /// host delivers a prompt to a busy agent. Takes them into the transcript and
    /// runs a turn.
    ///
    /// Returns [`WakeOutcome::Empty`] — emitting no events at all —
    /// when there is nothing pending, which makes the binary's wake
    /// triggers idempotent: several may fire for the same work and the
    /// losers are cheap no-ops. Otherwise this is
    /// [`Agent::continue_turn`] minus the ends-in-user-message
    /// precondition — the drained notifications and queued messages are
    /// themselves the user-role messages that make the transcript
    /// valid for inference.
    pub async fn wake(&mut self, cancel: CancellationToken) -> Result<WakeOutcome, TurnError> {
        // Only this agent takes what waits for it, and every drain point
        // holds `&mut self`. A host can still withdraw an input between
        // this check and the drain, and the turn then runs without it.
        if self.store.waiting(self.agent_id).is_empty() {
            return Ok(WakeOutcome::Empty);
        }
        self.cancellation = cancel;
        self.run_top_level_turn(None, None)
            .await
            .map(|()| WakeOutcome::Ran)
    }

    /// Run a turn against the existing transcript
    /// without appending a new user message.
    ///
    /// Used after a recoverable turn error, when the user's input
    /// (or the synthesized tool_result message that closed the
    /// previous tool batch) is already in the transcript and we
    /// want to retry inference without re-injecting a prompt. The
    /// transcript must end in a user-role message; calling this
    /// against an assistant-role last message would send the model
    /// an invalid request and is treated as a fatal misuse here.
    ///
    /// Like [`Agent::prompt`], the call is bracketed by
    /// [`AgentEvent::AgentStart`] / [`AgentEvent::AgentEnd`] events,
    /// and `cancel` is honoured the same way.
    pub async fn continue_turn(&mut self, cancel: CancellationToken) -> Result<(), TurnError> {
        // Check the projected role: a task notification has no stored wire
        // message but projects to a user message, so a notification-tailed
        // transcript is a valid provider request and must pass this guard.
        let last_is_user_or_tool_result = matches!(
            self.transcript
                .last()
                .and_then(|m| m.to_projected_wire(self.notification_presenter)),
            Some(Message::User(_)) | Some(Message::ToolResult(_))
        );
        if !last_is_user_or_tool_result {
            return Err(TurnError::Fatal(
                "continue_turn requires the transcript to end in a user-role message".into(),
            ));
        }
        self.cancellation = cancel;
        self.run_top_level_turn(None, None).await
    }

    /// Shared driver for [`Agent::prompt`] / [`Agent::continue_turn`]
    /// / [`Agent::wake`].
    ///
    /// `prompt` is `Some` for [`Agent::prompt`] /
    /// [`Agent::prompt_with_content`] (a fresh user message is
    /// appended before inference) and `None` for
    /// [`Agent::continue_turn`] and [`Agent::wake`] (the existing
    /// transcript — including any just-drained notifications — is fed back
    /// to the model unchanged).
    ///
    /// `stored` is sent once `prompt` is committed (see
    /// [`Self::prompt_stored`]).
    async fn run_top_level_turn(
        &mut self,
        prompt: Option<AgentMessage>,
        stored: Option<tokio::sync::oneshot::Sender<()>>,
    ) -> Result<(), TurnError> {
        let mut assignment_guard =
            assignment::AssignmentTurnGuard(self.assignment.clone().filter(|a| a.is_pending()));
        self.store
            .turn_started(self.agent_id)
            .await
            .map_err(TurnError::Fatal)?;
        // Announce the turn as `AgentStart` / `AgentEnd` on the bus.
        // Neither carries a message: what the turn stored is read from
        // the session's store.
        self.bus
            .emit(AgentEvent::AgentStart {
                agent_id: self.agent_id,
                assignment_pending: self.assignment.as_ref().is_some_and(|a| a.is_pending()),
            })
            .await;

        let mut outcome = match self.prepare_code_mode().await {
            Ok(()) => self.run_top_level_turn_inner(prompt, stored).await,
            Err(error) => Err(error),
        };
        if self.cancellation.is_cancelled()
            && let Some(mode) = &self.code_mode
        {
            if let Err(error) = mode.interrupt().await {
                outcome = Err(TurnError::Fatal(error));
            }
        }

        // The turn's end is stored before it is announced, so whoever
        // hears of the end finds the agent as it left it. A turn that is
        // dropped or panics never gets here, and whoever joins its task
        // ends it.
        let end = match &outcome {
            Ok(()) => store::TurnEnd::Finished,
            Err(TurnError::Aborted) => store::TurnEnd::Cancelled,
            Err(_) => store::TurnEnd::Failed,
        };
        if let Err(error) = self.store.turn_ended(self.agent_id, end).await
            && outcome.is_ok()
        {
            outcome = Err(TurnError::Fatal(error));
        }

        let reply = if matches!(outcome, Err(TurnError::Aborted)) {
            None
        } else {
            assignment_guard.0.as_ref().and_then(|a| a.take_reply())
        };

        let waiting = outcome.is_ok() && self.session_state.lock().wait_requested;
        self.bus
            .emit(AgentEvent::AgentEnd {
                agent_id: self.agent_id,
                waiting,
                assignment_pending: self.assignment.as_ref().is_some_and(|a| a.is_pending()),
            })
            .await;

        if let Some(reply) = reply {
            let _ = reply.send(match &outcome {
                Ok(()) => self.sub_agent_outcome(),
                Err(err) => Err(err.to_string().into()),
            });
        }
        assignment_guard.0 = None;

        outcome
    }

    async fn run_top_level_turn_inner(
        &mut self,
        prompt: Option<AgentMessage>,
        stored: Option<tokio::sync::oneshot::Sender<()>>,
    ) -> Result<(), TurnError> {
        // A synthetic continuation was prepared before this task started. Newer
        // steering and user input must follow it, not be superseded by it.
        let prompt = match prompt {
            Some(message)
                if matches!(&message.kind, message::AgentMessageKind::InternalContext(_)) =>
            {
                self.record_input(message).await?;
                None
            }
            other => other,
        };
        // Notifications that arrived while the agent was idle land before
        // the user's new message, in arrival order.
        self.drain_task_notices().await?;

        // Pending input is taken here: steering first (more urgent),
        // then follow-up. On a wake this is where a user's message
        // that waited enters the transcript.
        self.drain_context().await?;
        self.drain_inputs(PendingKind::Steering).await?;
        self.drain_inputs(PendingKind::FollowUp).await?;

        if let Some(user_message) = prompt {
            self.record_input(user_message).await?;
            if let Some(stored) = stored {
                let _ = stored.send(());
            }
        }

        // Accept and store input before waiting, so the host can process a
        // prompt/kill aimed at a stopped child while its parent waits. The
        // assignment, not a second application-level waiter, owns this gate.
        let assignments = self.sub_agent_registry.restored_assignments();
        if !assignments.is_empty() {
            for (_, assignment) in &assignments {
                tokio::select! {
                    biased;
                    _ = self.cancellation.cancelled() => {
                        for (_, pending) in &assignments { pending.cancel(); }
                        for (_, pending) in &assignments { pending.wait_report().await; }
                        return Err(TurnError::Aborted);
                    }
                    _ = assignment.wait_report() => {}
                }
            }
            // The child reports were committed while this turn waited.
            self.drain_task_notices().await?;
        }
        self.execute_turn().await
    }

    /// Run a single sub-agent turn. Used internally by the `agent`
    /// builtin via [`ToolContext::spawn_agent`]; not for top-level
    /// use.
    ///
    /// Appends `prompt` as a user message on the sub-agent's own
    /// transcript, runs the round loop, and returns the
    /// final assistant text the sub-agent produced.
    pub async fn run_single_turn(&mut self, prompt: String) -> Result<SubAgentOutcome, BoxError> {
        let prompt = AgentMessage::wire(Message::User(UserMessage::text(prompt)));
        let already_completed = self.committed_report.is_some();
        let ended = self.run_top_level_turn(Some(prompt), None).await;
        if !already_completed && let Some(outcome) = &self.committed_report {
            if let Err(error) = ended {
                tracing::warn!("turn failed after its run completed: {error}");
            }
            return Ok(outcome.clone());
        }
        ended?;
        self.sub_agent_outcome()
    }

    /// Configure delivery of an open run's report. The notification commits
    /// with its successful final response and run end, before any wake.
    pub fn set_run_notification(
        &mut self,
        build: impl Fn(&SubAgentOutcome) -> AgentMessage + Send + Sync + 'static,
    ) {
        self.run_notification = Some(Arc::new(build));
    }

    fn sub_agent_outcome(&self) -> Result<SubAgentOutcome, BoxError> {
        sub_agent_outcome(&self.transcript)
    }

    /// Execute the rounds of one turn against the in-memory
    /// transcript: run inference, process any tool calls, append
    /// each result, loop until the assistant responds without tool
    /// calls.
    ///
    /// Each message of the turn (the assistant's response, every tool
    /// result) is stored by its own call to the session's store. None is
    /// announced: a reader is given the entry.
    ///
    /// Cancellation is honoured at three checkpoints:
    ///
    /// 1. **Streaming inference.** The `response_stream.next()`
    ///    poll is `select!`-ed against [`Self::cancellation`]; on
    ///    cancel the running partial is projected onto a synthetic
    ///    `AssistantMessage { stop_reason: Aborted }` and stored like
    ///    any other response, so readers see a clean shutdown.
    /// 2. **Provider-side cancel.** The token also rides on
    ///    [`SimpleStreamOptions::base.cancel`] so the provider's
    ///    own SSE loop tears down the HTTP request and emits an
    ///    `AssistantMessageEvent::Error { reason: Aborted }`
    ///    terminal. Either path (1) or (2) wins the race; both
    ///    end in `TurnError::Aborted`.
    /// 3. **Tool execution.** Each `execute_tool().await` is
    ///    `select!`-ed against the token. On cancel we synthesize
    ///    `is_error: true` tool-result messages for the running
    ///    tool *and* every remaining tool call in the batch so
    ///    the transcript never carries a `tool_use` without a
    ///    matching `tool_result`.
    async fn execute_turn(&mut self) -> Result<(), TurnError> {
        self.session_state.lock().wait_requested = false;

        // Number of streaming retries observed for the current
        // inference. Reported on `StreamRetry` events so listeners
        // can render "retrying… (attempt N)" indicators.
        let mut retry_attempt: u32 = 0;
        let mut retry_strategy = None;

        'outer: loop {
            self.check_code_mode_store()?;
            // Pre-iteration cancel check (cheap atomic). Lets us
            // skip an inference when cancel fired between rounds
            // (e.g. while we were in the tool batch below).
            if self.cancellation.is_cancelled() {
                return Err(TurnError::Aborted);
            }

            // Admission precedes the context drain. A racing edit can deliver
            // newer text with an older revision, never authorize tools against
            // a revised objective the model has not seen.
            self.admit_goal_inference(self.cancellation.clone()).await?;
            self.drain_context().await?;

            // `MessageStart` says an inference begins, before any
            // content. The host's goal accounting attributes a
            // sub-agent's inference by it.
            self.bus
                .emit(AgentEvent::MessageStart {
                    agent_id: self.agent_id,
                })
                .await;

            // A background commit can fail while admission or a listener awaits.
            // Recheck at the provider boundary, not only at the loop's start.
            self.check_code_mode_store()?;
            let mut response_stream = self.run_inference_streaming();
            let cancel = self.cancellation.clone();

            // Terminal `AssistantMessage` captured from the stream's
            // `Done` (success) or `Error` (failure) event. The
            // unified streaming protocol guarantees exactly one
            // terminal event per stream, so once this is `Some` we
            // break out and stop polling.
            let mut final_message: Option<AssistantMessage> = None;
            let mut final_was_error = false;
            // Running snapshot of the latest partial, used to
            // synthesize the aborted terminal when our local
            // `select!` wins the cancel race against the provider's
            // own abort path.
            let mut latest_partial = self.empty_assistant_message();
            let mut aborted_during_stream = false;

            loop {
                tokio::select! {
                    biased;

                    // Cancel arm wins ties so a `cancel()` fired
                    // between iterations stops the awaited stream poll.
                    // Already-queued facts are drained without waiting
                    // before the aborted terminal is synthesized.
                    _ = cancel.cancelled() => {
                        aborted_during_stream = true;
                        let ready_events = response_stream.drain_ready();
                        let mut ready_nonterminals = Vec::new();
                        for event in ready_events {
                            latest_partial = event.partial().clone();
                            if event.is_terminal() {
                                break;
                            }
                            ready_nonterminals.push(event);
                        }

                        for event in ready_nonterminals {
                            let partial = event.partial().clone();
                            self.bus
                                .emit(AgentEvent::MessageUpdate {
                                    agent_id: self.agent_id,
                                    message: AgentMessage::wire(Message::Assistant(partial)),
                                    event,
                                })
                                .await;
                        }
                        break;
                    }

                    maybe_event = response_stream.next() => {
                        let Some(event) = maybe_event else { break };

                        // Capture the terminal frames before forwarding so we
                        // can break out of the loop with the finalized
                        // message. The forwarded `MessageUpdate` still flows
                        // through for every event so listeners see the
                        // complete streaming protocol.
                        match &event {
                            AssistantMessageEvent::Done { message, .. } => {
                                final_message = Some(message.clone());
                                final_was_error = false;
                            }
                            AssistantMessageEvent::Error { error, .. } => {
                                final_message = Some(error.clone());
                                final_was_error = true;
                            }
                            _ => {}
                        }
                        latest_partial = event.partial().clone();

                        // Forward the provider event as a `MessageUpdate` on
                        // the bus. Renderers consume the inner
                        // `AssistantMessageEvent` directly (drives text /
                        // thinking / tool-call blocks). Nothing of it is
                        // stored: the finalized message is, once the
                        // stream has terminated.
                        let partial = event.partial().clone();
                        let is_terminal = event.is_terminal();
                        self.bus
                            .emit(AgentEvent::MessageUpdate {
                                agent_id: self.agent_id,
                                message: AgentMessage::wire(Message::Assistant(partial)),
                                event,
                            })
                            .await;

                        if is_terminal {
                            break;
                        }
                    }
                }
            }

            // Resolve the terminal message. Three cases:
            //
            // 1. We saw a Done/Error event — use it directly.
            // 2. The stream ended without a terminal (channel closed
            //    silently) — fall back to `result()`, which
            //    synthesizes a transient-flavoured error.
            // 3. Our `select!` cancel arm fired — synthesize the
            //    aborted terminal from `latest_partial` and forward
            //    the matching `MessageUpdate` so streaming listeners
            //    see the terminal event.
            let final_message = if aborted_during_stream {
                // Adapters seal every partial they emit. Keeping that
                // pricing at the provider boundary preserves protocol-specific
                // service tiers without duplicating their arithmetic here.
                let aborted_event = AssistantMessageEvent::aborted(latest_partial.clone());
                let aborted_message = aborted_event.partial().clone();
                self.bus
                    .emit(AgentEvent::MessageUpdate {
                        agent_id: self.agent_id,
                        message: AgentMessage::wire(Message::Assistant(aborted_message.clone())),
                        event: aborted_event,
                    })
                    .await;
                aborted_message
            } else {
                match final_message {
                    Some(m) => m,
                    None => {
                        // The stream ended without emitting Done / Error;
                        // pull the synthesized terminal from the
                        // side-channel.
                        final_was_error = true;
                        response_stream.result().await
                    }
                }
            };
            drop(response_stream);

            // Provider-side cancellation (in the model layer) surfaces
            // as a terminal `Error` event with `category == Aborted`.
            let is_aborted_err = final_was_error
                && final_message
                    .error
                    .as_ref()
                    .is_some_and(|e| e.category == ErrorCategory::Aborted);

            // Store the response, then take it into the transcript.
            // Success, error and abort are all stored. A renderer
            // finalizes its assistant slot when it is given the entry,
            // so nothing is announced here.
            //
            // The transcript takes a success, and an aborted partial so
            // that resume sees the same shape the live session did. The
            // wire-transform layer
            // (`aj_models::transform::transform_messages`, rule 5) drops
            // `stop_reason == Aborted` assistant messages, and their
            // orphaned `tool_call` IDs, before the next inference, so the
            // model never sees the half-formed response. A response that
            // failed otherwise is retried or ends the turn, and the
            // transcript does not take it.
            let message = AgentMessage::wire(Message::Assistant(final_message.clone()));
            let completed = !final_was_error
                && !aborted_during_stream
                && !final_message
                    .content
                    .iter()
                    .any(|c| matches!(c, AssistantContent::ToolCall(_)));
            if completed && let AgentId::Sub(child) = self.agent_id {
                self.check_code_mode_store()?;
                let outcome =
                    sub_agent_outcome(std::slice::from_ref(&message)).map_err(TurnError::Fatal)?;
                let notice = self.run_notification.as_ref().map(|build| build(&outcome));
                let ended = self
                    .store
                    .sub_agent_response(child, &message, &outcome, notice.as_ref())
                    .await
                    .map_err(TurnError::Fatal)?;
                if ended {
                    self.committed_report = Some(outcome.clone());
                    if let Some(assignment) = &self.assignment {
                        assignment.report_committed();
                        if let Some(reply) = assignment.take_reply() {
                            let _ = reply.send(Ok(outcome));
                        }
                    }
                }
            } else {
                self.store_message(&message).await?;
            }
            if aborted_during_stream || is_aborted_err || !final_was_error {
                self.transcript.push(message);
            }

            // Retain the terminal message for the host's post-turn
            // policy (overflow classification, occupancy). It covers
            // success, error, and abort alike.
            self.last_assistant = Some(final_message.clone());

            if aborted_during_stream {
                return Err(TurnError::Aborted);
            }

            if final_was_error {
                let assistant_err = final_message.error.clone();
                // Route a provider-side abort onto the same
                // `TurnError::Aborted` path the streaming-side `select!`
                // uses so callers see one cancellation shape regardless
                // of which side won the race.
                if is_aborted_err {
                    return Err(TurnError::Aborted);
                }
                // Auto-retry the transport-transient categories with
                // backoff. `Transient` covers a stream that dropped
                // before its terminal frame (a truncated response):
                // retrying re-issues the request instead of surfacing a
                // cut-off answer as final.
                // `Overloaded` (provider 529/503) retries for the same
                // reason. `RateLimit` is also retryable but
                // must honour `retry_after_ms`, which this fixed backoff
                // does not; it surfaces as a recoverable error instead.
                let is_retryable = assistant_err.as_ref().is_some_and(|e| {
                    matches!(
                        e.category,
                        ErrorCategory::Overloaded | ErrorCategory::Transient
                    )
                });
                if is_retryable {
                    if retry_strategy.is_none() {
                        retry_strategy = Some(Self::create_retry_strategy());
                    }
                    let retry_sleep = retry_strategy.as_mut().expect("known to be some").next();
                    if let Some(retry_sleep) = retry_sleep {
                        // The failed attempt's error is already stored
                        // with its message (`AssistantMessage.error`). We
                        // emit only the retry cadence here so a renderer
                        // can show a "retrying…" indicator without
                        // duplicating that error.
                        let err_text = assistant_err
                            .as_ref()
                            .map(|e| e.message.clone())
                            .unwrap_or_else(|| "model stream failed".to_string());
                        retry_attempt = retry_attempt.saturating_add(1);
                        self.bus
                            .emit(AgentEvent::StreamRetry {
                                agent_id: self.agent_id,
                                attempt: retry_attempt,
                                delay: retry_sleep,
                                error: err_text,
                            })
                            .await;
                        // Retry sleep is `select!`-ed against cancel
                        // so a Ctrl+C during the backoff window
                        // doesn't have to wait out the timer.
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => return Err(TurnError::Aborted),
                            _ = tokio::time::sleep(retry_sleep) => {}
                        }
                        continue 'outer;
                    }
                }

                // Non-retryable / retry-exhausted: surface a
                // recoverable turn error so the binary keeps the
                // session alive and the user can re-prompt.
                let detail = assistant_err
                    .map(|e| e.message)
                    .unwrap_or_else(|| "model stream failed without details".to_string());
                return Err(TurnError::Recoverable(detail.into()));
            }

            // Reset the retry budget after a successful inference.
            retry_strategy = None;
            retry_attempt = 0;

            self.check_code_mode_store()?;
            let response = final_message;
            let round_usage = response.usage.clone();

            // Collect tool calls off the finalized assistant
            // content.
            let tool_calls: Vec<(String, String, serde_json::Value)> = response
                .content
                .iter()
                .filter_map(|c| match c {
                    AssistantContent::ToolCall(ToolCall {
                        id,
                        name,
                        arguments,
                        ..
                    }) => Some((id.clone(), name.clone(), arguments.clone())),
                    _ => None,
                })
                .collect();
            let has_tool_use = !tool_calls.is_empty();

            self.account_usage(&round_usage);

            // Execute tool calls if any
            if has_tool_use {
                // Partition the batch into contiguous concurrency
                // groups and run each group through a bounded pool.
                // `Sequential` tools (file edits) are singleton
                // barrier groups; a contiguous sequence of `Parallel` tools
                // becomes one group that runs concurrently. Groups run
                // one at a time and each is fully finalized before the
                // next starts, so a `Sequential` tool never overlaps
                // its neighbours. Within a group the results land in
                // the order the calls finish.
                let cap = self.max_tool_concurrency;
                let groups = group_tool_calls(tool_calls, |name| {
                    self.tool_definitions
                        .get(name)
                        .is_some_and(|def| def.execution_mode != ExecutionMode::Sequential)
                });

                let mut aborted = false;
                // How many calls of this round got a result on the
                // path that was not cancelled.
                let mut round_tool_results = 0usize;
                for group in groups {
                    if aborted {
                        // An earlier group was cancelled. Synthesize
                        // cancelled `tool_result`s for the remaining
                        // calls so no `tool_use` is left
                        // without a matching `tool_result`. Each emits
                        // its own ToolExecutionStart / ToolExecutionEnd
                        // bracket so listeners get a uniform shape.
                        for (call_id, tool_name, args) in group {
                            self.bus
                                .emit(AgentEvent::ToolExecutionStart {
                                    agent_id: self.agent_id,
                                    call_id: call_id.clone(),
                                    tool: tool_name.clone(),
                                    args,
                                })
                                .await;
                            let cancelled = cancelled_tool_outcome(&tool_name);
                            self.finalize_tool_result(&call_id, &tool_name, cancelled)
                                .await?;
                        }
                        continue;
                    }

                    // Drive the group's calls concurrently, capped at
                    // `cap`. Each future only borrows `&self`, so the
                    // whole group can be in flight at once.
                    //
                    // `buffer_unordered` yields each result when its call
                    // finishes, and the result is stored then. A host
                    // that dies while a slow call runs keeps the result
                    // of every call that finished. The stored order is
                    // the order of the transcript and of the next
                    // request. A result names its call, so nothing
                    // needs the results in call order. Each call yields
                    // one result, real or cancelled, so each is stored
                    // once.
                    //
                    // The transcript takes the stored results once the
                    // group no longer borrows the agent. A cancelled
                    // call flips `aborted`, which drains every
                    // remaining group as cancelled above before we
                    // return `Aborted`.
                    let mut stored: Vec<AgentMessage> = Vec::new();
                    let mut failed = None;
                    {
                        let mut results = futures::stream::iter(group.into_iter().map(
                            |(call_id, tool_name, args)| {
                                self.run_tool_call(call_id, tool_name, args, cancel.clone())
                            },
                        ))
                        .buffer_unordered(cap);
                        while let Some(result) = results.next().await {
                            let stored_result = match result {
                                Ok(RunToolResult {
                                    call_id,
                                    tool_name,
                                    outcome,
                                    aborted: call_aborted,
                                }) => {
                                    aborted = aborted || call_aborted;
                                    self.store_tool_result(&call_id, &tool_name, outcome).await
                                }
                                Err(error) => Err(error),
                            };
                            match stored_result {
                                Ok(message) => {
                                    round_tool_results += 1;
                                    stored.push(message);
                                }
                                Err(error) => {
                                    failed = Some(error);
                                    break;
                                }
                            }
                        }
                    }
                    self.transcript.extend(stored);
                    if let Some(error) = failed {
                        return Err(error);
                    }
                }

                if aborted {
                    return Err(TurnError::Aborted);
                }

                // Waiting must not suppress the inference that receives sibling
                // results. Clear a mixed-batch request before any stop hook can
                // end the turn, so it cannot label that end or affect later steps.
                if round_tool_results != 1 {
                    self.session_state.lock().wait_requested = false;
                }

                // Consult the should-stop-after-round hook (if
                // installed). Returning `true` ends the turn here
                // with no follow-up inference, even though tool
                // calls completed successfully. Typical use:
                // context-window guards, per-turn budget caps.
                if let Some(hook) = self.should_stop_after_round.clone() {
                    if hook().await {
                        break;
                    }
                }

                if self.cancellation.is_cancelled() {
                    return Err(TurnError::Aborted);
                }
                if self.session_state.lock().wait_requested {
                    break;
                }
                if let Some(hook) = self.before_continuation.clone() {
                    hook(self, self.cancellation.clone()).await?;
                }
                if self.cancellation.is_cancelled() {
                    return Err(TurnError::Aborted);
                }

                // Notifications that arrived while the tool batch ran reach
                // the model immediately before the next inference
                // step.
                self.drain_task_notices().await?;

                // Steering messages the user queued during the tool
                // batch are injected here, right after the tool
                // results and before the next inference — the urgent
                // path. Follow-up messages are left for the wake drain
                // when the turn ends.
                self.drain_context().await?;
                self.drain_inputs(PendingKind::Steering).await?;

                // Continue the round loop to get the model's
                // response to tool results.
                continue;
            } else {
                // The turn is finished. Every message of it is stored
                // already: there is no per-turn save.
                break;
            }
        }

        Ok(())
    }

    /// Take the task notifications that wait for this agent into the
    /// transcript, in the order their tasks ended.
    ///
    /// Each becomes one typed
    /// [`AgentMessageKind::TaskNotification`] entry, so it is kept and
    /// renders like any other message. Only when the
    /// entry projects onto the wire does it acquire the
    /// `<task-notification>` framing (see
    /// [`AgentMessage::to_projected_wire`]).
    ///
    /// [`AgentMessageKind::TaskNotification`]: crate::message::AgentMessageKind::TaskNotification
    async fn drain_task_notices(&mut self) -> Result<(), TurnError> {
        if let Some(mode) = &self.code_mode {
            for text in mode.notifications() {
                self.record_input(AgentMessage::internal_context(text))
                    .await?;
            }
        }
        self.take_waiting(WaitingKind::TaskNotification).await?;
        Ok(())
    }

    /// Take every item of `kind` that waits for this agent, oldest first:
    /// the store stores each as its message, then the transcript holds
    /// it. Returns whether anything was taken.
    ///
    /// A refused commit fails this with the item still waiting in the
    /// store, so the next turn takes it.
    async fn take_waiting(&mut self, kind: WaitingKind) -> Result<bool, TurnError> {
        let mut taken = false;
        loop {
            let stored = self.store.take_waiting(self.agent_id, kind).await;
            let Some(message) = stored.map_err(TurnError::Fatal)? else {
                return Ok(taken);
            };
            taken = true;
            self.transcript.push(message);
        }
    }

    async fn drain_context(&mut self) -> Result<(), TurnError> {
        if let Some(text) = self.context.take() {
            self.record_input(AgentMessage::internal_context(text))
                .await?;
        }
        Ok(())
    }

    /// Store `message`, then take it into the transcript.
    ///
    /// A store that refuses fails this before the transcript changes, so
    /// the transcript only ever holds what was stored. An assistant
    /// message follows the same order.
    async fn record_input(&mut self, message: AgentMessage) -> Result<(), TurnError> {
        self.store_message(&message).await?;
        self.transcript.push(message);
        Ok(())
    }

    /// Store a finished `message` on this agent's thread. Returns once the
    /// commit landed. On an error nothing was stored, and the caller must
    /// not hold the message.
    async fn store_message(&self, message: &AgentMessage) -> Result<(), TurnError> {
        self.store
            .message(self.agent_id, message)
            .await
            .map_err(TurnError::Fatal)?;
        Ok(())
    }

    /// Take the input of `kind` that waits for this agent into the
    /// transcript as user messages, then announce what still waits with a
    /// `QueueUpdate`. Returns whether anything was taken.
    ///
    /// These are genuine user messages with no `<task-notification>`
    /// wrapper: the user typed them while the agent was busy, so they
    /// read like any prompt.
    async fn drain_inputs(&mut self, kind: PendingKind) -> Result<bool, TurnError> {
        if !self.take_waiting(WaitingKind::Input(kind)).await? {
            return Ok(false);
        }
        let (steering, follow_up) = self.store.waiting(self.agent_id).queued();
        self.bus
            .emit(AgentEvent::QueueUpdate {
                agent_id: self.agent_id,
                steering,
                follow_up,
            })
            .await;
        Ok(true)
    }

    /// Project a finalized [`ToolOutcome`] onto a unified
    /// [`Message::ToolResult`] entry, store it, announce that the call
    /// ended (`ToolExecutionEnd`), and append it to the transcript.
    /// Shared between the success and cancellation paths of
    /// [`Self::execute_turn`] so the stored shape is identical
    /// regardless of why the outcome was produced.
    async fn finalize_tool_result(
        &mut self,
        tool_id: &str,
        tool_name: &str,
        outcome: ToolOutcome,
    ) -> Result<(), TurnError> {
        let message = self.store_tool_result(tool_id, tool_name, outcome).await?;
        self.transcript.push(message);
        Ok(())
    }

    /// [`Self::finalize_tool_result`] without the transcript: store the
    /// result, announce that the call ended, and return the message the
    /// caller then takes into the transcript.
    async fn store_tool_result(
        &self,
        tool_id: &str,
        tool_name: &str,
        outcome: ToolOutcome,
    ) -> Result<AgentMessage, TurnError> {
        // Project the outcome onto a unified [`Message::ToolResult`]
        // entry. The structured `details` ride on the message as
        // `details: Option<Value>`, which is where every reader gets a
        // result from. The event below only says the call ended.
        let details_value = serde_json::to_value(&outcome.details).ok();
        let tool_result = ToolResultMessage {
            tool_call_id: tool_id.to_string(),
            tool_name: tool_name.to_string(),
            content: outcome.content,
            details: details_value,
            is_error: outcome.is_error,
            timestamp: 0,
        };
        let message = AgentMessage::wire(Message::ToolResult(tool_result));
        self.store_message(&message).await?;

        self.bus
            .emit(AgentEvent::ToolExecutionEnd {
                agent_id: self.agent_id,
                call_id: tool_id.to_string(),
                tool: tool_name.to_string(),
                is_error: outcome.is_error,
            })
            .await;
        Ok(message)
    }

    /// Creates a retry strategy for handling overloaded API errors.
    fn create_retry_strategy() -> impl Iterator<Item = Duration> {
        ExponentialBackoff::from_millis(100)
            .max_delay(Duration::from_secs(2))
            .take(10)
            .map(jitter)
    }

    /// Build an empty [`AssistantMessage`] stamped with the agent's
    /// active provider / api / model identity: the partial a cancelled
    /// inference ends with when no provider event arrived.
    fn empty_assistant_message(&self) -> AssistantMessage {
        AssistantMessage {
            content: Vec::new(),
            api: self.model_info.api.clone(),
            provider: self.model_info.provider.clone(),
            model: self.model_info.id.clone(),
            account: None,
            response_id: None,
            usage: aj_models::types::Usage::default(),
            stop_reason: StopReason::Stop,
            error: None,
            timestamp: 0,
        }
    }

    /// Run a single streaming inference against the agent's
    /// in-memory transcript and return the resulting
    /// [`AssistantMessageEventStream`].
    ///
    /// Projects the agent's [`AgentMessage`] transcript onto the
    /// unified [`aj_models::types::Message`] sequence the
    /// [`Provider`] trait expects, builds a
    /// [`Context`] / [`SimpleStreamOptions`] pair, and hands them
    /// to [`Provider::stream_simple`]. The agent does not block
    /// on the stream here: it's returned to the caller, which
    /// polls it inside [`Self::execute_turn`]'s outer retry loop.
    fn run_inference_streaming(&self) -> AssistantMessageEventStream {
        let thinking = self.default_thinking.clone();

        tracing::debug!(?thinking, "thinking effort");

        let system_prompt = self.assembled_system_prompt.clone();

        let messages = transcript_to_messages(&self.transcript, self.notification_presenter);
        // Defense-in-depth `image_block` gate: scrub image bytes
        // from the wire-bound vector before they reach the
        // provider. Runs ahead of `transform_messages` (which the
        // provider applies); since `block_user_images` replaces
        // every `UserContent::Image` block with a text placeholder,
        // the subsequent non-vision downgrade in `transform_messages`
        // becomes a no-op on these blocks. The transcript itself is
        // untouched so persistence and future turns retain the bytes.
        let messages = if self.block_images {
            let mut m = messages;
            aj_models::transform::block_user_images(&mut m);
            m
        } else {
            messages
        };
        let tools = self.tools.clone();

        let context = Context {
            system_prompt: Some(system_prompt),
            messages,
            tools,
        };

        // Thread the agent's per-turn cancellation token into the
        // provider so a `cancel()` tears down the in-flight HTTP
        // request and SSE loop instead of waiting for the response
        // to finish. The provider emits an
        // `AssistantMessageEvent::Error { reason: Aborted, ... }`
        // terminal on cancel — see [`AssistantMessageEvent::aborted`].
        // The same token is also `select!`-ed in `execute_turn` so
        // the agent stops polling the moment cancel fires, regardless
        // of how quickly the provider task winds down.
        let mut base = self.stream_options.clone();
        base.cancel = Some(self.cancellation.clone());

        let options = SimpleStreamOptions {
            base,
            reasoning: thinking_config_to_level(thinking.as_ref()),
        };

        self.provider
            .stream_simple(&self.model_info, &context, &options)
    }

    /// Capture the runtime capabilities used by direct and composed calls.
    fn tool_runner(&self) -> execution::ToolRunner {
        let context = SessionContextWrapper {
            notification_presenter: self.notification_presenter,
            code_mode_requested: self.code_mode_requested,
            session_state: self.session_state.clone(),
            assembled_system_prompt: self.assembled_system_prompt.clone(),
            disabled_tools: self.disabled_tools.clone(),
            provider: Arc::clone(&self.provider),
            model_info: Arc::clone(&self.model_info),
            stream_options: self.stream_options.clone(),
            sub_agent_tools: self.tool_definitions.values().cloned().collect(),
            parent_bus: self.bus.clone(),
            store: Arc::clone(&self.store),
            agent_id: self.agent_id,
            cancellation: self.cancellation.child_token(),
            block_images: self.block_images,
            default_thinking: self.default_thinking.clone(),
            speed: self.speed.clone(),
            sub_agent_registry: self.sub_agent_registry.clone(),
            task_registry: self.task_registry.clone(),
            goal_control: self.goal_control.clone(),
            goal_revision: self.inference_goal_revision,
            call_id: String::new(),
            tool_name: String::new(),
            tool_args: serde_json::Value::Null,
        };
        let mut tools = self.tool_definitions.clone();
        if self.code_mode_requested
            && code_mode::eligible(&self.model_info, self.provider.as_ref())
            && let Some(wait) = tools.get("wait").cloned()
        {
            tools.insert("yield".into(), wait);
        }
        execution::ToolRunner {
            context,
            tools,
            before_hook: self.before_tool_call.clone(),
            after_hook: self.after_tool_call.clone(),
            access: Arc::clone(&self.tool_access),
            slots: Arc::clone(&self.tool_slots),
        }
    }

    async fn run_tool_call(
        &self,
        call_id: String,
        tool_name: String,
        tool_input: serde_json::Value,
        cancel: CancellationToken,
    ) -> Result<RunToolResult, TurnError> {
        self.check_code_mode_store()?;
        let runner = self.tool_runner();
        if let Some(mode) = &self.code_mode {
            if matches!(tool_name.as_str(), "exec" | "wait") {
                let result = runner
                    .run_with(
                        call_id.clone(),
                        tool_name.clone(),
                        tool_input,
                        cancel,
                        |input| mode.call(&tool_name, &call_id, input),
                    )
                    .await;
                self.check_code_mode_store()?;
                return result;
            }
            if !runner
                .tools
                .get(&tool_name)
                .is_some_and(|tool| tool.code_mode_exposure == tool::CodeModeExposure::DirectOnly)
            {
                return runner
                    .run_with(call_id, tool_name, tool_input, cancel, |_| async {
                        Err("Use exec to call nested tools in Code Mode".into())
                    })
                    .await;
            }
        }
        runner.run(call_id, tool_name, tool_input, cancel).await
    }

    fn check_code_mode_store(&self) -> Result<(), TurnError> {
        self.code_mode_store
            .lock()
            .expect("code mode store mutex poisoned")
            .check()
            .map_err(|error| TurnError::Fatal(error.into()))
    }

    #[cfg(test)]
    async fn execute_tool(
        &self,
        call_id: &str,
        tool_name: &str,
        tool_input: serde_json::Value,
    ) -> Result<ToolOutcome, BoxError> {
        self.tool_runner()
            .execute(call_id, tool_name, tool_input, self.cancellation.clone())
            .await
    }
}

/// What a session's sub-agents share with the agent that spawns them: its
/// event bus, store, working directory, environment overlay, task registry
/// and notification presenter. Clones share all of it.
///
/// The `agent` and `oracle` tools build a sub-agent through this inside a
/// tool call. A host takes one from its main agent
/// ([`Agent::sub_agent_builder`]) to build a sub-agent outside one, as when
/// it picks a stored run up again.
#[derive(Clone)]
pub struct SubAgentBuilder {
    notification_presenter: NotificationPresenter,
    /// The parent's. A sub-agent takes the working directory and shares the
    /// environment overlay, and keeps bookkeeping of its own.
    session_state: SessionState,
    bus: EventBus,
    store: Arc<dyn SessionStore>,
    task_registry: TaskRegistry,
}

/// What one sub-agent is built from.
pub struct SubAgentConfig {
    /// The `n` of its [`AgentId::Sub`].
    pub agent_id: usize,
    /// Its model, settings, tools and prompt suffix. The prompt-cache key
    /// in `stream_options` is the session's, and the builder scopes it to
    /// the sub-agent ([`sub_agent_session_id`]). The goal and wait tools
    /// are the main agent's and are left out.
    pub bundle: tool::SpawnAgentConfig,
    /// Whether the names of `bundle.tools` stay a ceiling for every tool
    /// catalog the sub-agent is given later ([`Agent::set_tools`]).
    pub restrict_tools: bool,
    /// The session's assembled system prompt, which the suffix follows.
    pub system_prompt: String,
    pub disabled_tools: Vec<String>,
    pub block_images: bool,
    pub code_mode: bool,
    /// The run a sub-agent continues: its transcript and committed Code
    /// Mode values. Both empty for a new one.
    pub transcript: Vec<AgentMessage>,
    pub code_mode_store: BTreeMap<String, serde_json::Value>,
}

impl SubAgentBuilder {
    /// Build the sub-agent `config` describes. It emits on the shared bus
    /// as `Sub(agent_id)`, owns its tasks and waiting input under that id,
    /// and holds a cancellation token nothing fires: the caller installs
    /// the one its run belongs to. The caller also retains it
    /// ([`SubAgentRegistry`]).
    pub fn build(&self, config: SubAgentConfig) -> Agent {
        let SubAgentConfig {
            agent_id,
            bundle,
            restrict_tools,
            system_prompt,
            disabled_tools,
            block_images,
            code_mode,
            transcript,
            code_mode_store,
        } = config;
        let allowed_tool_names =
            restrict_tools.then(|| bundle.tools.iter().map(|tool| tool.name.clone()).collect());
        let mut tools = bundle.tools;
        tools.retain(|tool| {
            !matches!(
                tool.name.as_str(),
                "create_goal" | "get_goal" | "update_goal" | "wait"
            )
        });
        // Scoping the cache key keeps the sub-agent's distinct prefix from
        // colliding with the main thread's or a sibling's. A bundle without
        // a key (a provider that does not key caching on it) leaves the
        // sub-agent without one too.
        let mut stream_options = bundle.stream_options;
        if let Some(base) = stream_options.session_id.as_deref() {
            stream_options.session_id = Some(sub_agent_session_id(base, agent_id));
        }
        let mut agent = Agent::with_provider(
            self.session_state.working_directory(),
            tools,
            disabled_tools,
            bundle.provider,
            bundle.model_info,
            stream_options,
            None,
            // It stores through the session's store, on its own thread.
            Arc::clone(&self.store),
            // Tasks the sub-agent starts land in the map the host
            // observes, with notifications scoped to its own id.
            self.task_registry.clone(),
        );
        agent.notification_presenter = self.notification_presenter;
        agent.allowed_tool_names = allowed_tool_names;
        agent.set_agent_id(AgentId::Sub(agent_id));
        agent.seed_session(AgentSeed {
            transcript,
            assembled_system_prompt: Some(format!(
                "{system_prompt}{}",
                bundle.system_prompt_suffix
            )),
            // A sub-agent spawns none of its own.
            sub_agent_counter: 0,
            code_mode_store,
        });
        agent.set_block_images(block_images);
        // Tool subshells read the session's overlay through the sub-agent's
        // own context, and a later change to it reaches them.
        agent.session_state.session_env = Arc::clone(&self.session_state.session_env);
        agent.set_default_thinking(bundle.thinking);
        agent.set_speed(bundle.speed);
        agent.set_code_mode(code_mode);
        // Every event the sub-agent emits reaches the listeners registered
        // on its parent, tagged with `Sub(n)`.
        agent.set_bus(self.bus.clone());
        agent
    }
}

/// A live, re-promptable agent handle shared between the runtime and
/// the binary. Wrapping in a `tokio::sync::Mutex` lets a turn lock the
/// agent across `.await` points while other agents run concurrently.
pub type SharedAgent = Arc<tokio::sync::Mutex<Agent>>;

/// Registry of retained sub-agents keyed by their `Sub(n)` index.
///
/// Cheaply cloneable; all clones share one map. The inner
/// [`std::sync::Mutex`] guards only map lookups and inserts and is
/// never held across `.await` — a `SharedAgent`'s own
/// `tokio::sync::Mutex` is what callers lock to drive a turn.
///
/// The binary injects one instance onto the main agent so both share
/// the same map: the main agent inserts each sub-agent on spawn, the
/// binary inserts the ones it builds from a stored run, and it resolves
/// handles to drive continuations. Sub-agents never set
/// one — they can't spawn, since the `agent` tool is filtered out of
/// their toolset. Callers that never inject one (tests) get
/// the default-empty registry; retained sub-agents then live for the
/// lifetime of the owning `Agent` and drop with it.
#[derive(Clone, Default)]
pub struct SubAgentRegistry {
    inner: Arc<StdMutex<BTreeMap<usize, RetainedAgent>>>,
}

struct RetainedAgent {
    agent: SharedAgent,
    assignment: Option<Arc<ForegroundAssignment>>,
}

impl SubAgentRegistry {
    /// Retain `agent` under key `n`, with no foreground assignment. For a
    /// host that built the agent from a stored run. A handle already
    /// retained under `n` is replaced.
    pub fn insert(&self, n: usize, agent: SharedAgent) {
        self.insert_with_assignment(n, agent, None);
    }

    /// Retain an agent with the foreground assignment its host restored.
    pub fn insert_with_assignment(
        &self,
        n: usize,
        agent: SharedAgent,
        assignment: Option<Arc<ForegroundAssignment>>,
    ) {
        self.inner
            .lock()
            .expect("registry mutex poisoned")
            .insert(n, RetainedAgent { agent, assignment });
    }

    /// Resolve the live handle for `Sub(n)`, if one is retained.
    pub fn get(&self, n: usize) -> Option<SharedAgent> {
        self.inner
            .lock()
            .expect("registry mutex poisoned")
            .get(&n)
            .map(|entry| Arc::clone(&entry.agent))
    }

    /// The pending foreground assignment, if this child still has a caller.
    pub fn assignment(&self, n: usize) -> Option<Arc<ForegroundAssignment>> {
        self.inner
            .lock()
            .expect("registry mutex poisoned")
            .get(&n)
            .and_then(|entry| entry.assignment.clone())
            .filter(|assignment| assignment.is_pending())
    }

    /// Restored foreground assignments still owing a durable report, including
    /// cancelled ones whose host has not recorded the end yet.
    pub fn restored_assignments(&self) -> Vec<(usize, Arc<ForegroundAssignment>)> {
        self.inner
            .lock()
            .expect("registry mutex poisoned")
            .iter()
            .filter_map(|(n, retained)| {
                retained
                    .assignment
                    .as_ref()
                    .filter(|a| a.needs_host_report())
                    .map(|a| (*n, Arc::clone(a)))
            })
            .collect()
    }

    pub fn restored_assignment(&self, n: usize) -> Option<Arc<ForegroundAssignment>> {
        self.inner
            .lock()
            .expect("registry mutex poisoned")
            .get(&n)
            .and_then(|retained| retained.assignment.clone())
            .filter(|a| a.needs_host_report())
    }

    /// Whether the original tool call, rather than a restored host, handles
    /// this run's failure. Successful completion is owned by the child.
    pub fn returns_to_call(&self, n: usize) -> bool {
        self.inner
            .lock()
            .expect("registry mutex poisoned")
            .get(&n)
            .and_then(|retained| retained.assignment.as_ref())
            .is_some_and(|assignment| assignment.returns_to_call())
    }

    /// Whether the original foreground call dropped without settling. A
    /// completed run may already be stored when its caller unwinds.
    pub fn abandoned_call(&self, n: usize) -> bool {
        let inner = self.inner.lock().expect("registry mutex poisoned");
        let assignment = inner.get(&n).and_then(|entry| entry.assignment.as_ref());
        assignment.is_some_and(|assignment| assignment.abandoned_call())
    }

    /// Stop retaining `Sub(n)`. For a host whose store no longer holds
    /// what the handle's transcript does. The host retains the sub-agent
    /// again when it builds it from its stored run.
    pub fn remove(&self, n: usize) {
        self.inner
            .lock()
            .expect("registry mutex poisoned")
            .remove(&n);
    }

    /// Retained sub-agent indices in ascending order.
    pub fn ids(&self) -> Vec<usize> {
        self.inner
            .lock()
            .expect("registry mutex poisoned")
            .keys()
            .copied()
            .collect()
    }

    /// Drop every retained handle.
    ///
    /// For a host that moves a session's head to another branch: a
    /// sub-agent the new branch does not show must not stay addressable,
    /// or a prompt to one would grow the branch that was left. The host
    /// retains a sub-agent again when it builds it from its stored run.
    pub fn clear(&self) {
        self.inner.lock().expect("registry mutex poisoned").clear();
    }
}

/// One live background task tracked by the [`TaskRegistry`].
struct TaskEntry {
    owner: AgentId,
    /// The tool call that launched the task. Recorded here, not just on
    /// the `TaskStart` event, because a client that rebuilds its task
    /// table from a registry snapshot has no other way to route the
    /// task's output back to the cell that launched it.
    call_id: String,
    kind: TaskKind,
    label: String,
    status: TaskStatus,
    started_at: Instant,
    /// Child of the registry's root token. Cancelled by
    /// [`TaskRegistry::kill`] or transitively by
    /// [`TaskRegistry::shutdown`]; the task's driver observes it and
    /// flips the status via [`TaskRegistry::finish`].
    cancel: CancellationToken,
    output: Arc<dyn TaskOutputSource>,
    /// Whether [`TaskRegistry::kill`] asked for this task to be stopped.
    /// Set before the token is cancelled, so a driver that sees the token
    /// fire can tell a stop from the registry letting go.
    kill_requested: bool,
    /// Whether the session's [`TaskStore`] holds the task (see
    /// [`TaskRegistry::record`]). A recorded task belongs to its record,
    /// not to this registry.
    recorded: bool,
    /// The id of the task's task notification, when it has a fixed one
    /// (see [`TaskRegistry::announce_loss`]).
    notice_id: Option<String>,
}

/// Display snapshot of one task, for the picker and the footer.
#[derive(Clone, Debug)]
pub struct TaskSummary {
    /// Task id.
    pub id: TaskId,
    /// Agent that owns the task and receives its notifications.
    pub owner: AgentId,
    /// Tool call that launched the task, which is how its output finds
    /// the cell that started it.
    pub call_id: String,
    /// What kind of work the task runs.
    pub kind: TaskKind,
    /// Display label (command / task description).
    pub label: String,
    /// Current lifecycle status.
    pub status: TaskStatus,
    /// When the task was registered.
    pub started_at: Instant,
}

/// Outcome of [`Agent::wake`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WakeOutcome {
    /// Nothing waited; nothing ran and no events were
    /// emitted.
    Empty,
    /// What waited was taken into the transcript and a turn ran
    /// against it.
    Ran,
}

/// A task that outlives the process, as a [`TaskStore`] records it.
#[derive(Clone, Debug)]
pub struct RecordedTask {
    pub id: TaskId,
    /// The agent that started the work and receives its notification.
    pub owner: AgentId,
    /// The tool call that launched the work.
    pub call_id: String,
    pub label: String,
    /// What the tool needs to find the work again in a later process.
    /// Opaque here.
    pub state: serde_json::Value,
}

/// A session's durable record of background tasks. Its methods run on the
/// calling task's thread and must not block long.
pub trait TaskStore: Send + Sync {
    /// Allocate a session-wide id, committing it before returning. A failure
    /// starts no task. Allocated ids remain used across registry replacement.
    fn allocate(&self) -> Result<TaskId, BoxError>;

    /// Record a running task that outlives this process. On an error
    /// nothing is recorded.
    fn record(&self, task: &RecordedTask) -> Result<(), BoxError>;

    /// Save `lost` as the notification `owner` gets if this host ends
    /// before task `id` does. It is for a later host: this one's agent is
    /// not shown it. On an error nothing is saved.
    fn announce_loss(
        &self,
        id: TaskId,
        owner: AgentId,
        lost: &AgentMessage,
    ) -> Result<(), BoxError>;

    /// End task `id`: save `notice`, drop the task's record if it has one,
    /// and hold the notification as waiting for `owner`'s agent (see
    /// [`store::SessionStore::take_waiting`]), as one step. It replaces an
    /// announced loss saved under the same id. On an error nothing
    /// happened.
    fn finish(&self, id: TaskId, owner: AgentId, notice: &AgentMessage) -> Result<(), BoxError>;
}

struct TaskRegistryInner {
    entries: BTreeMap<TaskId, TaskEntry>,
    /// Where tasks are recorded and where the notification of an ended
    /// task waits for its owner.
    store: Arc<dyn TaskStore>,
    /// Detached drivers that have not returned yet. Status is a user-facing
    /// lifecycle fact, while this map is the ownership fence: a task is not
    /// quiescent until its driver has finished every terminal event and
    /// dropped everything it could still write through.
    drivers: HashMap<TaskId, TaskDriver>,
    /// Session work that is not itself a displayed background task: driven
    /// foreground turns and process cleanup transferred out of a dropped tool
    /// future. The session lock cannot be released while any lease remains.
    cleanups: usize,
    /// Terminal cutoff for this session's detached drivers. Registrations can
    /// race shutdown while a turn is still being cancelled, so the cutoff is
    /// sticky and applies to drivers attached afterwards too.
    drivers_aborted: bool,
}

struct TaskDriver {
    abort: Option<tokio::task::AbortHandle>,
    /// Agent drivers can be aborted after the graceful cutoff because every
    /// nested process resource transfers its teardown into a tracked cleanup
    /// lease when its tool future drops. A top-level bash driver remains polled
    /// through its normal cancellation and reap path.
    force_abort: bool,
}

/// Shared registry of background tasks, sibling of
/// [`SubAgentRegistry`].
///
/// Cheaply cloneable; all clones share one map. The inner mutex guards
/// short map operations only and is never held across `.await`. Task
/// cancel tokens are children of `root_cancel`, which is
/// session-scoped: the binary cancels it on shutdown, so a background
/// task survives turn end and its driver does not survive the session.
/// A task the session's [`TaskStore`] recorded keeps running without its
/// driver (see [`TaskRegistry::record`]). Every other task ends with it.
#[derive(Clone)]
pub struct TaskRegistry {
    inner: Arc<StdMutex<TaskRegistryInner>>,
    root_cancel: CancellationToken,
    /// Signalled on every status flip; [`TaskRegistry::wait_terminal`]
    /// waiters wake and re-check under the lock. One registry-wide
    /// `Notify` (rather than a channel per entry) keeps `TaskEntry`
    /// simple — status flips happen once per task lifetime, so the
    /// herd of re-checking waiters is tiny.
    status_changed: Arc<tokio::sync::Notify>,
}

/// A registry on a [`store::MemoryStore`] of its own, for a test that
/// reads nothing back from the store.
#[cfg(any(test, feature = "test-support"))]
impl Default for TaskRegistry {
    fn default() -> Self {
        Self::new(Arc::new(store::MemoryStore::default()))
    }
}

/// Owns one detached task driver from registration through completion.
///
/// The task entry exists before its driver is spawned, so shutdown cannot miss
/// work in the handoff window. [`Self::spawn`] moves this registration into the
/// Tokio task as its completion guard.
/// Dropping an unspawned registration settles the entry as killed.
pub struct TaskDriverRegistration {
    registry: TaskRegistry,
    task_id: TaskId,
}

impl TaskDriverRegistration {
    /// Spawn `driver` and retain cancellation and completion ownership in the
    /// task registry.
    pub fn spawn(self, driver: impl std::future::Future<Output = ()> + Send + 'static) {
        let registry = self.registry.clone();
        let task_id = self.task_id;
        let handle = tokio::spawn(async move {
            let _guard = self;
            driver.await;
        });
        registry.arm_driver(task_id, handle.abort_handle());
    }
}

impl TaskDriverRegistration {
    /// Give up a task whose launch failed before anyone was told of it.
    /// The registry forgets the entry. Its id stays used.
    pub fn abandon(self) {
        let mut inner = self
            .registry
            .inner
            .lock()
            .expect("task registry mutex poisoned");
        inner.entries.remove(&self.task_id);
        // Dropping `self` settles the driver record.
    }
}

impl Drop for TaskDriverRegistration {
    fn drop(&mut self) {
        self.registry.finish_driver(self.task_id);
    }
}

/// One non-background-task operation that belongs to the session writer
/// lifetime.
///
/// Dropping the guard publishes completion to
/// [`TaskRegistry::wait_for_quiescence`].
/// A resource whose `Drop` spawns asynchronous cleanup moves this guard into
/// that cleanup future rather than releasing it at the handoff.
pub struct TaskCleanupGuard {
    registry: TaskRegistry,
}

impl Drop for TaskCleanupGuard {
    fn drop(&mut self) {
        {
            let mut inner = self
                .registry
                .inner
                .lock()
                .expect("task registry mutex poisoned");
            inner.cleanups -= 1;
        }
        self.registry.status_changed.notify_waiters();
    }
}

impl TaskRegistry {
    /// An empty registry that records its tasks in `store`, the
    /// session's, and has the notification of an ended task wait there.
    pub fn new(store: Arc<dyn TaskStore>) -> Self {
        Self {
            inner: Arc::new(StdMutex::new(TaskRegistryInner {
                entries: BTreeMap::new(),
                store,
                drivers: HashMap::new(),
                cleanups: 0,
                drivers_aborted: false,
            })),
            root_cancel: CancellationToken::new(),
            status_changed: Arc::default(),
        }
    }

    /// Retain the session writer lifetime for work outside the displayed
    /// background-task driver map.
    pub fn track_cleanup(&self) -> TaskCleanupGuard {
        self.inner
            .lock()
            .expect("task registry mutex poisoned")
            .cleanups += 1;
        TaskCleanupGuard {
            registry: self.clone(),
        }
    }

    /// Commit identity before any registry state or work can reference it.
    fn allocate(&self) -> Result<TaskId, BoxError> {
        let store = Arc::clone(
            &self
                .inner
                .lock()
                .expect("task registry mutex poisoned")
                .store,
        );
        store.allocate()
    }

    fn register_entry(
        &self,
        id: TaskId,
        owner: AgentId,
        call_id: String,
        kind: TaskKind,
        label: String,
        output: Arc<dyn TaskOutputSource>,
    ) -> CancellationToken {
        let cancel = self.root_cancel.child_token();
        let mut inner = self.inner.lock().expect("task registry mutex poisoned");
        inner.entries.insert(
            id,
            TaskEntry {
                owner,
                call_id,
                kind,
                label,
                status: TaskStatus::Running,
                started_at: Instant::now(),
                cancel: cancel.clone(),
                output,
                kill_requested: false,
                recorded: false,
                notice_id: None,
            },
        );
        cancel
    }

    /// Save task `id` in the session's [`TaskStore`], with the `state` its
    /// tool needs to find the work again. From then on the task belongs
    /// to its record: only [`Self::kill`] stops it, and [`Self::shutdown`]
    /// ends its driver and leaves the work running. On an error nothing
    /// is recorded.
    pub fn record(&self, id: TaskId, state: serde_json::Value) -> Result<(), BoxError> {
        let (store, task) = {
            let inner = self.inner.lock().expect("task registry mutex poisoned");
            let store = Arc::clone(&inner.store);
            let entry = inner.entries.get(&id).ok_or("no such background task")?;
            let task = RecordedTask {
                id,
                owner: entry.owner,
                call_id: entry.call_id.clone(),
                label: entry.label.clone(),
                state,
            };
            (store, task)
        };
        store.record(&task)?;
        let mut inner = self.inner.lock().expect("task registry mutex poisoned");
        if let Some(entry) = inner.entries.get_mut(&id) {
            entry.recorded = true;
        }
        Ok(())
    }

    /// Register the driver of a task an earlier registry recorded, under
    /// the id it has. The task started `running_for` ago. `None` when this
    /// registry already tracks that id.
    ///
    /// The registration is consumed as [`Self::register_driver`]'s is.
    #[allow(clippy::too_many_arguments)]
    pub fn resume_driver(
        &self,
        id: TaskId,
        owner: AgentId,
        call_id: String,
        kind: TaskKind,
        label: String,
        running_for: Duration,
        output: Arc<dyn TaskOutputSource>,
    ) -> Option<(CancellationToken, TaskDriverRegistration)> {
        let now = Instant::now();
        let cancel = self.root_cancel.child_token();
        let mut inner = self.inner.lock().expect("task registry mutex poisoned");
        if inner.entries.contains_key(&id) {
            return None;
        }
        inner.entries.insert(
            id,
            TaskEntry {
                owner,
                call_id,
                kind,
                label,
                status: TaskStatus::Running,
                started_at: now.checked_sub(running_for).unwrap_or(now),
                cancel: cancel.clone(),
                output,
                kill_requested: false,
                recorded: true,
                notice_id: None,
            },
        );
        inner.drivers.insert(
            id,
            TaskDriver {
                abort: None,
                force_abort: false,
            },
        );
        drop(inner);
        Some((
            cancel,
            TaskDriverRegistration {
                registry: self.clone(),
                task_id: id,
            },
        ))
    }

    /// Insert a synthetic task entry with no detached driver.
    ///
    /// Test fixtures use this to stage registry states directly. Production
    /// task creation must use [`TaskRegistry::register_driver`], so every live
    /// entry has cancellation and completion ownership.
    #[cfg(any(test, feature = "test-support"))]
    pub fn register_unowned_for_test(
        &self,
        owner: AgentId,
        call_id: String,
        kind: TaskKind,
        label: String,
        output: Arc<dyn TaskOutputSource>,
    ) -> (TaskId, CancellationToken) {
        let id = self.allocate().expect("fixture task allocation");
        let cancel = self.register_entry(id, owner, call_id, kind, label, output);
        (id, cancel)
    }

    /// Register a task whose detached driver must be cancelled and reaped with
    /// this registry.
    ///
    /// The returned registration must be consumed by
    /// [`TaskDriverRegistration::spawn`] without an await in between. The
    /// pending driver record makes shutdown safe even if it begins in that
    /// synchronous handoff window.
    pub fn register_driver(
        &self,
        owner: AgentId,
        call_id: String,
        kind: TaskKind,
        label: String,
        output: Arc<dyn TaskOutputSource>,
    ) -> Result<(TaskId, CancellationToken, TaskDriverRegistration), BoxError> {
        let id = self.allocate()?;
        Ok(self.register_driver_as(id, owner, call_id, kind, label, output))
    }

    /// Register an already allocated id without touching the store. A child
    /// run commits its spawn between allocation and this synchronous handoff.
    fn register_driver_as(
        &self,
        id: TaskId,
        owner: AgentId,
        call_id: String,
        kind: TaskKind,
        label: String,
        output: Arc<dyn TaskOutputSource>,
    ) -> (TaskId, CancellationToken, TaskDriverRegistration) {
        let force_abort = matches!(kind, TaskKind::Agent { .. });
        let cancel = self.register_entry(id, owner, call_id, kind, label, output);
        let mut inner = self.inner.lock().expect("task registry mutex poisoned");
        inner.drivers.insert(
            id,
            TaskDriver {
                abort: None,
                force_abort,
            },
        );
        drop(inner);
        (
            id,
            cancel,
            TaskDriverRegistration {
                registry: self.clone(),
                task_id: id,
            },
        )
    }

    fn arm_driver(&self, id: TaskId, abort: tokio::task::AbortHandle) {
        let abort_now = {
            let mut inner = self.inner.lock().expect("task registry mutex poisoned");
            let drivers_aborted = inner.drivers_aborted;
            let Some(driver) = inner.drivers.get_mut(&id) else {
                // The driver can finish on another runtime worker before the
                // spawning task records its abort handle.
                return;
            };
            driver.abort = Some(abort.clone());
            drivers_aborted && driver.force_abort
        };
        if abort_now {
            abort.abort();
        }
    }

    fn finish_driver(&self, id: TaskId) {
        {
            let mut inner = self.inner.lock().expect("task registry mutex poisoned");
            inner.drivers.remove(&id);
            match inner.entries.get_mut(&id) {
                // The work goes on under its record. This registry only
                // stops watching it, and a later one picks it up.
                Some(entry) if entry.status == TaskStatus::Running && entry.recorded => {
                    inner.entries.remove(&id);
                }
                // An aborted or panicked driver cannot publish its normal
                // terminal event. The registry still must not report work as
                // live after the task that owned it is gone.
                Some(entry) if entry.status == TaskStatus::Running => {
                    entry.status = TaskStatus::Killed;
                }
                _ => {}
            }
        }
        self.status_changed.notify_waiters();
    }

    /// Current status plus a stateless output snapshot for task `id`.
    /// `None` for unknown ids.
    pub fn read(&self, id: TaskId) -> Option<(TaskStatus, TaskRead)> {
        // Snapshot outside the lock: the source's own locking is its
        // business and we keep registry lock hold times minimal.
        let (status, output) = {
            let inner = self.inner.lock().expect("task registry mutex poisoned");
            let entry = inner.entries.get(&id)?;
            (entry.status, Arc::clone(&entry.output))
        };
        Some((status, output.snapshot()))
    }

    /// Current status of task `id` and the file holding its full output,
    /// without reading any of it. `None` for unknown ids.
    pub fn spill_path(&self, id: TaskId) -> Option<(TaskStatus, Option<PathBuf>)> {
        let (status, output) = {
            let inner = self.inner.lock().expect("task registry mutex poisoned");
            let entry = inner.entries.get(&id)?;
            (entry.status, Arc::clone(&entry.output))
        };
        Some((status, output.spill_path()))
    }

    /// Cancel task `id`'s token. The driver observes the cancellation
    /// and flips the status. Returns `false` for unknown ids.
    pub fn kill(&self, id: TaskId) -> bool {
        let mut inner = self.inner.lock().expect("task registry mutex poisoned");
        match inner.entries.get_mut(&id) {
            Some(entry) => {
                entry.kill_requested = true;
                entry.cancel.cancel();
                true
            }
            None => false,
        }
    }

    /// Whether [`Self::kill`] was called for task `id`. The driver of a
    /// recorded task reads this when its token fires: without a kill, the
    /// registry is only letting go and the work keeps running.
    pub fn kill_requested(&self, id: TaskId) -> bool {
        let inner = self.inner.lock().expect("task registry mutex poisoned");
        inner
            .entries
            .get(&id)
            .is_some_and(|entry| entry.kill_requested)
    }

    /// Record task `id`'s new status. No-op for unknown ids.
    ///
    /// A terminating driver saves the task's end first (see
    /// [`TaskRegistry::save_end`]).
    pub fn set_status(&self, id: TaskId, status: TaskStatus) {
        {
            let mut inner = self.inner.lock().expect("task registry mutex poisoned");
            if let Some(entry) = inner.entries.get_mut(&id) {
                entry.status = status;
            }
        }
        self.status_changed.notify_waiters();
    }

    /// Save, before the work goes on, the notification task `id`'s owner gets if
    /// this host ends before the task does. For a task that lives in the
    /// host's memory and leaves no other stored trace, a Code Mode cell:
    /// nothing else would tell a later host that it existed.
    ///
    /// `lost` is saved under its own id, and the task's task notification
    /// takes that id (see [`Self::save_end`]). So the notification the owner
    /// gets is the announcement while the task is unfinished and its
    /// completion from the moment that is saved, and never both. A later
    /// host finds whichever is stored among the owner's pending work.
    ///
    /// On an error nothing is saved, and the caller does not start or
    /// keep the work.
    pub fn announce_loss(&self, id: TaskId, lost: AgentMessage) -> Result<(), BoxError> {
        let (store, owner) = {
            let inner = self.inner.lock().expect("task registry mutex poisoned");
            let entry = inner.entries.get(&id).ok_or("no such background task")?;
            (Arc::clone(&inner.store), entry.owner)
        };
        store.announce_loss(id, owner, &lost)?;
        let mut inner = self.inner.lock().expect("task registry mutex poisoned");
        if let Some(entry) = inner.entries.get_mut(&id) {
            entry.notice_id = Some(lost.id().to_owned());
        }
        Ok(())
    }

    /// Commit the end of task `id`: the session's store saves `notice` as
    /// the message it is delivered as and holds it as waiting for its
    /// owner, in the step that removes the task's record or replaces its
    /// announced loss ([`TaskStore::finish`]).
    ///
    /// The caller then records the terminal status with
    /// [`Self::set_status`]. That order matters: the status flip is what
    /// releases [`TaskRegistry::wait_terminal`] waiters, and a released
    /// waiter's agent must find the notification waiting. Otherwise a
    /// blocking read could return, its tool batch finalize, and the
    /// post-batch drain run, all before the notification existed,
    /// stranding it until the next drain point.
    ///
    /// On an error nothing has changed: the task still runs as far as the
    /// store and this registry can tell, so the caller tries again or
    /// leaves the task to a later host.
    pub fn save_end(&self, id: TaskId, notice: &TaskNotice) -> Result<(), BoxError> {
        let mut message = notice.to_message();
        let store = {
            let inner = self.inner.lock().expect("task registry mutex poisoned");
            if let Some(notice_id) = inner.entries.get(&id).and_then(|e| e.notice_id.clone()) {
                message.set_id(notice_id);
            }
            Arc::clone(&inner.store)
        };
        store.finish(id, notice.owner, &message)?;
        Ok(())
    }

    /// Terminate task `id`: [`Self::save_end`], then record `status`. On
    /// an error neither happened.
    pub fn finish(
        &self,
        id: TaskId,
        status: TaskStatus,
        notice: TaskNotice,
    ) -> Result<(), BoxError> {
        self.save_end(id, &notice)?;
        self.set_status(id, status);
        Ok(())
    }

    /// Current status of task `id`, `None` for unknown ids.
    pub fn status(&self, id: TaskId) -> Option<TaskStatus> {
        let inner = self.inner.lock().expect("task registry mutex poisoned");
        inner.entries.get(&id).map(|entry| entry.status)
    }

    /// Return the newest task entry for sub-agent `n`, with its status.
    ///
    /// The entry is the ownership record for a detached run: its lifetime
    /// hangs off the task's token rather than off a turn. Task ids are
    /// monotonic, so choosing the newest entry also defines the safe answer
    /// if an agent id is ever reused. A terminal status remains observable
    /// here after the run's `AgentEnd`, until the registry itself is cleared.
    pub fn latest_agent_task(&self, n: usize) -> Option<(TaskId, TaskStatus)> {
        let inner = self.inner.lock().expect("task registry mutex poisoned");
        inner
            .entries
            .iter()
            .rev()
            .find(|(_, entry)| {
                matches!(entry.kind, TaskKind::Agent { agent_id, .. } if agent_id == n)
            })
            .map(|(id, entry)| (*id, entry.status))
    }

    /// Display snapshot of task `id`, `None` for unknown ids.
    pub fn summary(&self, id: TaskId) -> Option<TaskSummary> {
        let inner = self.inner.lock().expect("task registry mutex poisoned");
        inner.entries.get(&id).map(|entry| TaskSummary {
            id,
            owner: entry.owner,
            call_id: entry.call_id.clone(),
            kind: entry.kind.clone(),
            label: entry.label.clone(),
            status: entry.status,
            started_at: entry.started_at,
        })
    }

    /// Resolve once task `id` reaches a terminal status, returning
    /// that status. Resolves immediately for already-terminal tasks;
    /// returns `None` for unknown ids. Callers bound the wait
    /// themselves (`select!` against a timeout or a cancellation
    /// token).
    pub async fn wait_terminal(&self, id: TaskId) -> Option<TaskStatus> {
        loop {
            // Create the `Notified` future before checking status: a
            // `Notified` receives `notify_waiters` wakeups from the
            // moment it is created, so a flip landing between the
            // check and the await cannot be lost.
            let notified = self.status_changed.notified();
            match self.status(id) {
                None => return None,
                Some(status) if status.is_terminal() => return Some(status),
                Some(_) => {}
            }
            notified.await;
        }
    }

    /// Snapshot of every tracked task, in id order.
    pub fn snapshot(&self) -> Vec<TaskSummary> {
        let inner = self.inner.lock().expect("task registry mutex poisoned");
        inner
            .entries
            .iter()
            .map(|(id, entry)| TaskSummary {
                id: *id,
                owner: entry.owner,
                call_id: entry.call_id.clone(),
                kind: entry.kind.clone(),
                label: entry.label.clone(),
                status: entry.status,
                started_at: entry.started_at,
            })
            .collect()
    }

    /// Forget every tracked task.
    ///
    /// Contract: only valid when no driver is running. A host uses it when
    /// a session's head moves to another branch, having refused the switch
    /// while a task was live, so the entries it
    /// drops are all terminal and belong to the branch being left. The store
    /// retains allocated ids, so clearing memory cannot reuse one.
    pub fn clear(&self) {
        let mut inner = self.inner.lock().expect("task registry mutex poisoned");
        inner.entries.clear();
    }

    /// Hand the store the notification of a task this registry does not
    /// track. For fixtures: a task's own end goes through
    /// [`Self::finish`].
    #[cfg(any(test, feature = "test-support"))]
    pub fn push_notice(&self, notice: TaskNotice) {
        self.save_end(notice.task_id, &notice)
            .expect("the store takes the notification");
    }

    /// Cancel the session-scoped root token, which cancels every
    /// task's child token. Callers then await driver quiescence with
    /// a bounded grace via [`TaskRegistry::quiesce`].
    pub fn shutdown(&self) {
        self.root_cancel.cancel();
    }

    /// Abort every detached driver whose resources can be dropped
    /// synchronously.
    ///
    /// Callers first cancel the session root and allow a graceful quiescence
    /// window. This is the cutoff for a driver wedged in a listener or other
    /// await that does not observe the task token itself. Background bash
    /// drivers are not aborted here because dropping one delegates process
    /// reap to another task. They remain in the completion barrier and keep a
    /// session supervisor alive until normal cancellation reaps them. A safe
    /// registration still in its synchronous spawn handoff records the request
    /// and aborts as soon as its handle is attached.
    pub fn abort_drivers(&self) {
        let aborts = {
            let mut inner = self.inner.lock().expect("task registry mutex poisoned");
            inner.drivers_aborted = true;
            inner
                .drivers
                .values()
                .filter(|driver| driver.force_abort)
                .filter_map(|driver| driver.abort.clone())
                .collect::<Vec<_>>()
        };
        for abort in aborts {
            abort.abort();
        }
    }

    /// Wait until every tracked task reaches a terminal status and every
    /// detached driver has fully returned, bounded by `grace`.
    ///
    /// Returns `true` when the registry is quiescent (every entry
    /// terminal, or nothing tracked), `false` when the grace expired
    /// with a task still running. Callers fire
    /// [`TaskRegistry::shutdown`] first; drivers respond promptly to the root
    /// cancel (SIGKILL on the process group + reap, or a cancelled child run).
    /// A caller that cannot leave detached work behind can follow an expiry
    /// with [`TaskRegistry::abort_drivers`] and another quiescence wait.
    pub async fn quiesce(&self, grace: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + grace;
        loop {
            // Create the `Notified` future before the check so a flip
            // landing between the check and the await cannot be lost
            // (same pattern as `wait_terminal`).
            let notified = self.status_changed.notified();
            if self.all_terminal() {
                return true;
            }
            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return self.all_terminal();
            }
        }
    }

    /// Wait without a second deadline until every terminal status and detached
    /// driver completion has landed.
    ///
    /// Used after [`TaskRegistry::abort_drivers`]. Tokio task abortion is
    /// cooperative at await points, while process-owning drivers finish through
    /// their cancellation path. Returning before this barrier would let a
    /// snapshotted journal or child process outlive its session
    /// lock.
    pub async fn wait_for_quiescence(&self) {
        loop {
            let notified = self.status_changed.notified();
            if self.all_terminal() {
                return;
            }
            notified.await;
        }
    }

    fn all_terminal(&self) -> bool {
        let inner = self.inner.lock().expect("task registry mutex poisoned");
        inner.entries.values().all(|e| e.status.is_terminal())
            && inner.drivers.is_empty()
            && inner.cleanups == 0
    }
}

/// Session-scoped state read and mutated by tool calls through
/// [`ToolContext`], plus the agent loop's own turn / usage bookkeeping.
///
/// A cheaply-cloneable handle over one shared inner, mirroring
/// [`TaskRegistry`] / [`SubAgentRegistry`]: clones
/// share the same state. The inner [`std::sync::Mutex`] guards short
/// field/map operations only and is never held across `.await`, so
/// concurrent foreground tool calls can each hold a clone and mutate
/// session state without contending on a `&mut` borrow of the agent —
/// that borrow is what otherwise forces tool calls to run serially.
///
/// Crate-internal: the runtime owns this as a private [`Agent`] field
/// and exposes only the read accessors the host needs
/// (such as [`Agent::accumulated_usage`]), so the state itself never
/// appears in the public API.
#[derive(Clone)]
pub(crate) struct SessionState {
    inner: Arc<StdMutex<SessionStateInner>>,
    // Shared across the agent hierarchy without sharing per-agent bookkeeping.
    session_env: Arc<StdMutex<BTreeMap<String, String>>>,
}

#[derive(Debug)]
struct SessionStateInner {
    working_directory: PathBuf,
    accumulated_usage: Usage,
    sub_agent_counter: usize,
    wait_enabled: bool,
    wait_requested: bool,
}

impl SessionState {
    pub(crate) fn new(working_directory: PathBuf) -> Self {
        Self {
            inner: Arc::new(StdMutex::new(SessionStateInner {
                working_directory,
                accumulated_usage: Usage::default(),
                sub_agent_counter: 0,
                wait_enabled: false,
                wait_requested: false,
            })),
            session_env: Arc::new(StdMutex::new(BTreeMap::new())),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, SessionStateInner> {
        self.inner.lock().expect("session state mutex poisoned")
    }

    fn working_directory(&self) -> PathBuf {
        self.lock().working_directory.clone()
    }

    fn session_env(&self) -> BTreeMap<String, String> {
        self.session_env
            .lock()
            .expect("session env mutex poisoned")
            .clone()
    }

    fn set_session_env(&self, session_env: BTreeMap<String, String>) {
        *self.session_env.lock().expect("session env mutex poisoned") = session_env;
    }

    pub(crate) fn accumulated_usage(&self) -> Usage {
        self.lock().accumulated_usage.clone()
    }

    fn account_usage(&self, delta: &Usage) {
        self.lock().accumulated_usage.accumulate(delta);
    }

    fn next_sub_agent_id(&self) -> usize {
        let mut inner = self.lock();
        inner.sub_agent_counter += 1;
        inner.sub_agent_counter
    }

    /// Seed the subagent counter to `value` so subsequent
    /// [`SessionState::next_sub_agent_id`] calls mint ids strictly
    /// greater than `value`. Used on resume to avoid colliding
    /// with subagent subtrees already persisted in the log.
    fn seed_sub_agent_counter(&self, value: usize) {
        self.lock().sub_agent_counter = value;
    }
}

#[cfg(test)]
mod session_state_tests {
    use std::path::PathBuf;

    use super::SessionState;

    /// Covers the seam behind [`crate::AgentSeed::sub_agent_counter`]:
    /// a counter seeded to `n` mints ids strictly greater than `n`,
    /// so a resumed session never reuses persisted sub-agent ids.
    #[test]
    fn seeded_counter_mints_strictly_greater_ids() {
        let state = SessionState::new(PathBuf::from("/test"));
        state.seed_sub_agent_counter(3);
        assert_eq!(state.next_sub_agent_id(), 4);
        assert_eq!(state.next_sub_agent_id(), 5);
    }
}

#[cfg(test)]
mod sub_agent_session_id_tests {
    use super::sub_agent_session_id;

    #[test]
    fn scopes_base_key_to_agent_id() {
        let base = "2026-06-29-09-00-15-098";
        assert_eq!(
            sub_agent_session_id(base, 1),
            "2026-06-29-09-00-15-098:sub:1"
        );
        // Distinct ids yield distinct keys so siblings don't share a
        // cached prefix.
        assert_ne!(sub_agent_session_id(base, 1), sub_agent_session_id(base, 2));
        // Stays under the Responses API's 64-char prompt_cache_key cap.
        assert!(sub_agent_session_id(base, 9999).len() <= 64);
    }
}

#[cfg(test)]
mod task_registry_tests {
    use std::sync::Arc;
    use std::time::Duration;

    use tokio_util::sync::CancellationToken;

    use super::TaskRegistry;
    use crate::events::AgentId;
    use crate::tool::{TaskKind, TaskNotice, TaskOutputSource, TaskRead, TaskStatus};

    struct StubOutput;

    impl TaskOutputSource for StubOutput {
        fn snapshot(&self) -> TaskRead {
            TaskRead {
                output_tail: "tail".to_string(),
                ..TaskRead::default()
            }
        }
    }

    fn register(
        registry: &TaskRegistry,
        owner: AgentId,
        command: &str,
    ) -> (usize, CancellationToken) {
        registry.register_unowned_for_test(
            owner,
            "test-call".to_string(),
            TaskKind::Bash {
                command: command.to_string(),
            },
            command.to_string(),
            Arc::new(StubOutput),
        )
    }

    fn notice(owner: AgentId, task_id: usize, body: &str) -> TaskNotice {
        TaskNotice {
            owner,
            task_id,
            kind: TaskKind::Bash {
                command: "cmd".to_string(),
            },
            label: "cmd".to_string(),
            status: TaskStatus::Exited(Some(0)),
            body: body.to_string(),
        }
    }

    #[test]
    fn register_read_kill_snapshot() {
        let registry = TaskRegistry::default();
        let (id, cancel) = register(&registry, AgentId::Main, "sleep 5");
        assert_eq!(id, 1);

        let (status, read) = registry.read(id).expect("registered task is readable");
        assert_eq!(status, TaskStatus::Running);
        assert_eq!(read.output_tail, "tail");
        assert!(registry.read(999).is_none());

        let summaries = registry.snapshot();
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].id, 1);
        assert_eq!(summaries[0].owner, AgentId::Main);
        assert_eq!(summaries[0].label, "sleep 5");
        assert_eq!(summaries[0].status, TaskStatus::Running);

        // `kill` cancels the task's token; the driver is responsible
        // for flipping the status, mirrored here via `set_status`.
        assert!(registry.kill(id));
        assert!(cancel.is_cancelled());
        assert!(!registry.kill(999));
        registry.set_status(id, TaskStatus::Killed);
        let (status, _) = registry.read(id).expect("killed task stays readable");
        assert_eq!(status, TaskStatus::Killed);
        assert_eq!(registry.snapshot()[0].status, TaskStatus::Killed);
    }

    #[test]
    fn task_ids_are_monotonic_across_owners() {
        let registry = TaskRegistry::default();
        let (a, _) = register(&registry, AgentId::Main, "a");
        let (b, _) = register(&registry, AgentId::Sub(1), "b");
        let (c, _) = register(&registry, AgentId::Main, "c");
        assert_eq!((a, b, c), (1, 2, 3));
    }

    #[test]
    fn latest_agent_task_picks_the_newest_incarnation_and_its_status() {
        let registry = TaskRegistry::default();
        let (old, _) = registry.register_unowned_for_test(
            AgentId::Main,
            "old-call".to_string(),
            TaskKind::Agent {
                agent_id: 7,
                task: "old run".to_string(),
            },
            "old run".to_string(),
            Arc::new(StubOutput),
        );
        let (new, _) = registry.register_unowned_for_test(
            AgentId::Main,
            "new-call".to_string(),
            TaskKind::Agent {
                agent_id: 7,
                task: "new run".to_string(),
            },
            "new run".to_string(),
            Arc::new(StubOutput),
        );

        assert_eq!(
            registry.latest_agent_task(7),
            Some((new, TaskStatus::Running)),
            "the newest incarnation owns an agent id that was reused",
        );
        registry.set_status(new, TaskStatus::Exited(Some(0)));
        assert_eq!(
            registry.latest_agent_task(7),
            Some((new, TaskStatus::Exited(Some(0)))),
            "its terminal status stays authoritative over an older live entry",
        );
        assert_eq!(old, 1, "the fixture really staged an older entry");
    }

    /// A [`TaskStore`] that keeps what it is given and can be made to
    /// refuse.
    #[derive(Default)]
    struct RecordingStore {
        refuse: std::sync::atomic::AtomicBool,
        minted: std::sync::Mutex<Vec<TaskId>>,
        recorded: std::sync::Mutex<Vec<TaskId>>,
        /// Every notification saved, an announced loss included.
        notices: std::sync::Mutex<Vec<(TaskId, AgentMessage)>>,
        /// What waits for each owner.
        waiting: crate::store::MemoryStore,
        probe: std::sync::Mutex<Option<TaskRegistry>>,
    }

    impl RecordingStore {
        fn refused(&self) -> Result<(), crate::BoxError> {
            if self.refuse.load(std::sync::atomic::Ordering::SeqCst) {
                return Err("injected store failure".into());
            }
            Ok(())
        }

        fn waiting(&self, owner: AgentId) -> Vec<AgentMessage> {
            let waiting = crate::store::SessionStore::waiting(&self.waiting, owner);
            waiting.iter().cloned().map(Waiting::into_message).collect()
        }
    }

    impl super::TaskStore for RecordingStore {
        fn allocate(&self) -> Result<TaskId, crate::BoxError> {
            self.refused()?;
            let id = crate::TaskStore::allocate(&self.waiting)?;
            self.minted.lock().unwrap().push(id);
            Ok(id)
        }

        fn record(&self, task: &super::RecordedTask) -> Result<(), crate::BoxError> {
            self.refused()?;
            self.recorded.lock().unwrap().push(task.id);
            Ok(())
        }

        fn announce_loss(
            &self,
            id: TaskId,
            _: AgentId,
            lost: &AgentMessage,
        ) -> Result<(), crate::BoxError> {
            self.refused()?;
            self.notices.lock().unwrap().push((id, lost.clone()));
            Ok(())
        }

        fn finish(
            &self,
            id: TaskId,
            owner: AgentId,
            notice: &AgentMessage,
        ) -> Result<(), crate::BoxError> {
            self.refused()?;
            if let Some(probe) = &*self.probe.lock().unwrap() {
                let status = probe.status(id);
                assert_eq!(status, Some(TaskStatus::Running), "saved before it ends");
            }
            self.recorded.lock().unwrap().retain(|task| *task != id);
            self.notices.lock().unwrap().push((id, notice.clone()));
            self.waiting.notify(owner, notice.clone());
            Ok(())
        }
    }

    use crate::message::AgentMessage;
    use crate::queue::Waiting;
    use crate::tool::TaskId;

    /// A task's notification waits for its owner in the store before the
    /// task reads as ended, so whoever a terminal status releases finds
    /// it.
    #[test]
    fn a_task_end_is_saved_before_the_task_reads_as_ended() {
        let store = Arc::new(RecordingStore::default());
        let registry = TaskRegistry::new(Arc::<RecordingStore>::clone(&store));
        *store.probe.lock().unwrap() = Some(registry.clone());
        let (id, _) = register(&registry, AgentId::Main, "make");
        let ended = TaskStatus::Exited(Some(0));
        registry
            .finish(id, ended, notice(AgentId::Main, id, "done"))
            .expect("finish");
        assert_eq!(registry.status(id), Some(ended));
        assert_eq!(store.waiting(AgentId::Main).len(), 1);
        assert_eq!(store.notices.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn refused_allocation_registers_nothing() {
        let store = Arc::new(RecordingStore::default());
        let registry = TaskRegistry::new(Arc::<RecordingStore>::clone(&store));
        store
            .refuse
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(
            registry
                .register_driver(
                    AgentId::Main,
                    "call".into(),
                    TaskKind::Agent {
                        agent_id: 1,
                        task: "work".into()
                    },
                    "agent 1".into(),
                    Arc::new(StubOutput)
                )
                .is_err()
        );
        assert!(registry.snapshot().is_empty());
        assert!(registry.quiesce(Duration::ZERO).await);
        assert!(store.minted.lock().unwrap().is_empty());
        store
            .refuse
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let (id, _) = register(&registry, AgentId::Main, "works");
        assert_eq!(id, 1);
    }

    /// A recorded task whose end cannot be saved has not ended: it stays
    /// running and recorded, and no notification waits for its owner, so
    /// the record is still the one account of it.
    #[test]
    fn a_recorded_task_does_not_finish_unless_its_end_is_saved() {
        let store = Arc::new(RecordingStore::default());
        let registry = TaskRegistry::new(Arc::<RecordingStore>::clone(&store));
        let (id, _) = register(&registry, AgentId::Main, "sleep 5");
        assert_eq!(*store.minted.lock().unwrap(), vec![id]);
        registry.record(id, serde_json::json!({})).expect("record");

        store
            .refuse
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let refused = registry.finish(
            id,
            TaskStatus::Exited(Some(0)),
            notice(AgentId::Main, id, "x"),
        );
        assert!(refused.is_err());
        assert_eq!(registry.status(id), Some(TaskStatus::Running));
        assert_eq!(store.waiting(AgentId::Main).len(), 0);

        store
            .refuse
            .store(false, std::sync::atomic::Ordering::SeqCst);
        registry
            .finish(
                id,
                TaskStatus::Exited(Some(0)),
                notice(AgentId::Main, id, "x"),
            )
            .expect("finish");
        assert_eq!(registry.status(id), Some(TaskStatus::Exited(Some(0))));
        assert_eq!(store.waiting(AgentId::Main).len(), 1);
        assert!(store.recorded.lock().unwrap().is_empty());
    }

    /// A refused record leaves the task unrecorded. Its end is not accepted
    /// either while the store refuses it: nothing waits for an owner that
    /// the store did not save.
    #[test]
    fn a_task_is_recorded_only_by_a_store_that_accepts_it() {
        let store = Arc::new(RecordingStore::default());
        let registry = TaskRegistry::new(Arc::<RecordingStore>::clone(&store));
        let (id, _) = register(&registry, AgentId::Main, "a");
        store
            .refuse
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(registry.record(id, serde_json::json!({})).is_err());
        let ended = TaskStatus::Exited(Some(0));
        let finished = registry.finish(id, ended, notice(AgentId::Main, id, "x"));
        assert!(finished.is_err());
        assert_eq!(registry.status(id), Some(TaskStatus::Running));
        assert_eq!(store.waiting(AgentId::Main).len(), 0);
    }

    /// A task that lives in the host's memory announces its loss before it
    /// goes on. Its completion is saved under the announcement's id, so the
    /// store holds one notification for it at any time. A refused announcement
    /// is an error, and a refused completion leaves the announcement.
    #[test]
    fn an_announced_loss_is_replaced_by_the_completion_under_one_id() {
        let store = Arc::new(RecordingStore::default());
        let registry = TaskRegistry::new(Arc::<RecordingStore>::clone(&store));
        let (id, _) = register(&registry, AgentId::Main, "agent 1");
        let refuse = |refuse| {
            store
                .refuse
                .store(refuse, std::sync::atomic::Ordering::SeqCst)
        };

        refuse(true);
        let lost = crate::interrupted_run_notice(1);
        assert!(registry.announce_loss(id, lost.clone()).is_err());
        assert!(store.notices.lock().unwrap().is_empty());
        refuse(false);
        registry.announce_loss(id, lost.clone()).expect("announce");
        assert_eq!(
            store.waiting(AgentId::Main).len(),
            0,
            "an announced loss is for a later host"
        );

        refuse(true);
        let ended = TaskStatus::Exited(Some(0));
        let refused = registry.finish(id, ended, notice(AgentId::Main, id, "report"));
        assert!(refused.is_err());
        assert_eq!(store.waiting(AgentId::Main).len(), 0);
        refuse(false);
        registry
            .finish(id, ended, notice(AgentId::Main, id, "report"))
            .expect("finish");

        let saved = store.notices.lock().unwrap().clone();
        let ids: Vec<_> = saved.iter().map(|(_, notice)| notice.id()).collect();
        assert_eq!(ids, [lost.id(), lost.id()], "one id for both saves");
        let waiting = store.waiting(AgentId::Main);
        assert_eq!(waiting.len(), 1);
        assert_eq!(waiting[0].id(), lost.id());
        assert!(format!("{:?}", waiting[0]).contains("report"));
    }

    /// A shutdown ends a recorded task's driver without a kill and drops
    /// the entry. A kill is told apart by its flag.
    #[tokio::test]
    async fn a_recorded_task_leaves_a_shut_down_registry_without_a_kill() {
        let mut seen = Vec::new();
        for kill in [false, true] {
            let registry = TaskRegistry::new(Arc::new(RecordingStore::default()));
            let (id, cancel, driver) = registry
                .register_driver(
                    AgentId::Main,
                    "call".into(),
                    TaskKind::Bash {
                        command: "sleep 5".into(),
                    },
                    "sleep 5".into(),
                    Arc::new(StubOutput),
                )
                .expect("task allocation");
            registry.record(id, serde_json::json!({})).expect("record");
            let (probe, tx) = (registry.clone(), tokio::sync::oneshot::channel());
            let (tx, rx) = tx;
            driver.spawn(async move {
                cancel.cancelled().await;
                let _ = tx.send(probe.kill_requested(id));
            });
            if kill {
                assert!(registry.kill(id));
            } else {
                registry.shutdown();
            }
            seen.push(rx.await.expect("driver reports"));
            assert!(registry.quiesce(Duration::from_secs(5)).await);
            assert_eq!(registry.status(id), None, "the entry is gone");
        }
        assert_eq!(seen, vec![false, true]);

        // The store retains IDs independently of the registry being restored.
        let store = Arc::new(RecordingStore::default());
        for _ in 0..7 {
            crate::TaskStore::allocate(store.as_ref()).unwrap();
        }
        let registry = TaskRegistry::new(Arc::<RecordingStore>::clone(&store));
        let resumed = registry.resume_driver(
            7,
            AgentId::Main,
            "call".into(),
            TaskKind::Bash {
                command: "sleep 5".into(),
            },
            "sleep 5".into(),
            Duration::from_secs(90),
            Arc::new(StubOutput),
        );
        let (_, driver) = resumed.expect("a free id");
        let age = registry.summary(7).unwrap().started_at.elapsed();
        assert!(
            age >= Duration::from_secs(90),
            "it started earlier: {age:?}"
        );
        assert!(
            registry
                .resume_driver(
                    7,
                    AgentId::Main,
                    "call".into(),
                    TaskKind::Bash {
                        command: "sleep 5".into()
                    },
                    "sleep 5".into(),
                    Duration::ZERO,
                    Arc::new(StubOutput),
                )
                .is_none()
        );
        drop(driver);
        let (next, _) = register(&registry, AgentId::Main, "b");
        assert_eq!(next, 8, "ids continue above a resumed one");
        let replacement = TaskRegistry::new(store);
        let (next, _) = register(&replacement, AgentId::Main, "c");
        assert_eq!(next, 9, "replacing the registry needs no counter seeding");
    }

    #[test]
    fn shutdown_cancels_all_task_tokens() {
        let registry = TaskRegistry::default();
        let (_, cancel_a) = register(&registry, AgentId::Main, "a");
        let (_, cancel_b) = register(&registry, AgentId::Sub(3), "b");
        assert!(!cancel_a.is_cancelled());
        assert!(!cancel_b.is_cancelled());

        registry.shutdown();
        assert!(cancel_a.is_cancelled());
        assert!(cancel_b.is_cancelled());

        // Tasks registered after shutdown are born cancelled — the
        // root is already fired.
        let (_, cancel_c) = register(&registry, AgentId::Main, "c");
        assert!(cancel_c.is_cancelled());
    }

    /// `read` is a pure observation: an explicit terminal read does
    /// not consume the task notification, which waits until its owner's
    /// agent takes it.
    #[test]
    fn terminal_read_does_not_consume_notices() {
        let store = crate::store::MemoryStore::default();
        let registry = TaskRegistry::new(Arc::new(store.clone()));
        let (id, _) = register(&registry, AgentId::Main, "echo hi");
        registry.set_status(id, TaskStatus::Exited(Some(0)));
        registry.push_notice(notice(AgentId::Main, id, "done"));

        let (status, _) = registry.read(id).expect("terminal task stays readable");
        assert!(status.is_terminal());
        let waiting = crate::store::SessionStore::waiting(&store, AgentId::Main);
        assert_eq!(waiting.notifications(), 1);
    }

    #[tokio::test]
    async fn wait_terminal_resolves_on_status_flip() {
        let registry = TaskRegistry::default();
        let (id, _) = register(&registry, AgentId::Main, "sleep 5");

        // Unknown ids resolve immediately with `None`.
        assert_eq!(registry.wait_terminal(999).await, None);

        let wait = registry.wait_terminal(id);
        tokio::pin!(wait);
        assert!(futures::poll!(&mut wait).is_pending());
        registry.set_status(id, TaskStatus::Exited(Some(0)));
        let status = tokio::time::timeout(std::time::Duration::from_secs(5), wait)
            .await
            .expect("wait_terminal resolves once the status flips");
        assert_eq!(status, Some(TaskStatus::Exited(Some(0))));

        // Already-terminal tasks resolve immediately.
        assert_eq!(
            registry.wait_terminal(id).await,
            Some(TaskStatus::Exited(Some(0)))
        );
    }

    #[tokio::test]
    async fn quiesce_resolves_when_all_entries_are_terminal() {
        let registry = TaskRegistry::default();
        // An empty registry is trivially quiescent.
        assert!(registry.quiesce(std::time::Duration::from_millis(10)).await);

        let (a, _) = register(&registry, AgentId::Main, "a");
        let (b, _) = register(&registry, AgentId::Sub(1), "b");
        registry.set_status(a, TaskStatus::Exited(Some(0)));
        registry.set_status(b, TaskStatus::Killed);
        assert!(registry.quiesce(std::time::Duration::from_millis(10)).await);

        // A driver flipping its status during the wait resolves the
        // quiesce before the grace expires.
        let (c, _) = register(&registry, AgentId::Main, "c");
        let wait = registry.quiesce(std::time::Duration::from_secs(5));
        tokio::pin!(wait);
        assert!(futures::poll!(&mut wait).is_pending());
        registry.set_status(c, TaskStatus::Killed);
        assert!(
            matches!(futures::poll!(&mut wait), std::task::Poll::Ready(true)),
            "terminal entries resolve quiescence without spending its grace"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn terminal_status_does_not_quiesce_before_the_detached_driver_returns() {
        let registry = TaskRegistry::default();
        let (id, _cancel, driver) = registry
            .register_driver(
                AgentId::Main,
                "test-call".to_string(),
                TaskKind::Agent {
                    agent_id: 1,
                    task: "park after status".to_string(),
                },
                "agent 1".to_string(),
                Arc::new(StubOutput),
            )
            .expect("task allocation");
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        driver.spawn(async move {
            let _ = started_tx.send(());
            let _ = release_rx.await;
        });
        started_rx.await.expect("the tracked driver started");

        registry.set_status(id, TaskStatus::Exited(Some(0)));
        assert!(
            !registry.quiesce(std::time::Duration::from_millis(10)).await,
            "display status is not a completion fence for the driver"
        );

        release_tx.send(()).expect("release the tracked driver");
        assert!(
            registry.quiesce(std::time::Duration::from_secs(1)).await,
            "quiescence follows the real driver completion"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn dropping_an_unspawned_registration_settles_its_task() {
        let registry = TaskRegistry::default();
        let (id, _, driver) = registry
            .register_driver(
                AgentId::Main,
                "test-call".to_string(),
                TaskKind::Bash {
                    command: "not spawned".to_string(),
                },
                "not spawned".to_string(),
                Arc::new(StubOutput),
            )
            .expect("task allocation");
        assert!(!registry.quiesce(Duration::ZERO).await);
        drop(driver);
        assert_eq!(registry.status(id), Some(TaskStatus::Killed));
        assert!(registry.quiesce(Duration::ZERO).await);
    }

    #[tokio::test(start_paused = true)]
    async fn a_pre_spawn_abort_cutoff_kills_agents_but_preserves_bash_cleanup() {
        for abort_before_registration in [true, false] {
            for kind in [
                TaskKind::Agent {
                    agent_id: 1,
                    task: "pending".to_string(),
                },
                TaskKind::Bash {
                    command: "pending".to_string(),
                },
            ] {
                let is_agent = matches!(kind, TaskKind::Agent { .. });
                let registry = TaskRegistry::default();
                if abort_before_registration {
                    registry.abort_drivers();
                }
                let (id, _, driver) = registry
                    .register_driver(
                        AgentId::Main,
                        "test-call".to_string(),
                        kind,
                        "pending".to_string(),
                        Arc::new(StubOutput),
                    )
                    .expect("task allocation");
                if !abort_before_registration {
                    registry.abort_drivers();
                }
                let (release, released) = tokio::sync::oneshot::channel();
                driver.spawn(async move {
                    let _ = released.await;
                });
                assert_eq!(registry.quiesce(Duration::from_secs(1)).await, is_agent);
                if is_agent {
                    assert_eq!(registry.status(id), Some(TaskStatus::Killed));
                    assert!(release.send(()).is_err());
                } else {
                    assert_eq!(registry.status(id), Some(TaskStatus::Running));
                    release.send(()).expect("bash cleanup remains polled");
                    assert!(registry.quiesce(Duration::from_secs(1)).await);
                }
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn quiesce_times_out_gracefully_on_a_wedged_driver() {
        let registry = TaskRegistry::default();
        // The entry never flips terminal — a wedged driver. Quiesce
        // must return `false` once the grace expires rather than
        // hang.
        let (_, _cancel) = register(&registry, AgentId::Main, "wedged");
        assert!(!registry.quiesce(std::time::Duration::from_secs(2)).await);
    }
}

/// Owned runtime capabilities captured for tool execution. Clones share
/// session state and lifecycle registries without borrowing the agent loop.
#[derive(Clone)]
struct SessionContextWrapper {
    notification_presenter: NotificationPresenter,
    code_mode_requested: bool,
    session_state: SessionState,
    /// The fully-assembled system prompt of the calling agent,
    /// captured at the moment the tool is invoked. Sub-agents
    /// spawned through this wrapper inherit it, optionally with an
    /// explicitly configured suffix.
    assembled_system_prompt: String,
    disabled_tools: Vec<String>,
    /// Default provider handle for ordinary sub-agent spawns.
    provider: Arc<dyn Provider>,
    model_info: Arc<ModelInfo>,
    stream_options: StreamOptions,
    /// Snapshot of the parent's tool list. Sub-agents inherit this
    /// minus the tools that run a child agent (see
    /// [`tool::ToolDefinition::runs_child_agent`]). Cloning per-spawn is cheap because
    /// every `ErasedToolDefinition` field is `Clone` and the
    /// closure is `Arc`-shared.
    sub_agent_tools: Vec<ErasedToolDefinition>,
    /// Clone of the parent agent's event bus. Sub-agents share
    /// this bus so every event a child emits reaches the listeners
    /// the binary registered on the parent, tagged with
    /// [`AgentId::Sub`].
    parent_bus: EventBus,
    /// The parent agent's store. The wrapper stores the start and the end
    /// of a sub-agent run through it, and a sub-agent it spawns stores
    /// through it too.
    store: Arc<dyn SessionStore>,
    /// Identity of the agent whose tool call this wrapper serves.
    /// Surfaced through [`ToolContext::agent_id`], recorded as the
    /// owner of the background tasks this agent starts, and stored as
    /// the parent of the sub-agent runs it starts.
    agent_id: AgentId,
    /// Cancellation token surfaced through
    /// [`ToolContext::cancellation`]. Derived from the parent
    /// agent's token via [`CancellationToken::child_token`] so a
    /// future `Agent::cancel` reaches in-flight tools and any
    /// sub-agents they spawn.
    cancellation: CancellationToken,
    /// Parent's `image_block` setting; propagated to spawned
    /// sub-agents so the defense-in-depth gate stays uniform.
    block_images: bool,
    /// Parent's default thinking level; propagated to spawned
    /// sub-agents so they reason at the same effort as the parent
    /// (and so non-reasoning models never receive an explicit
    /// `disabled` they reject) rather than always defaulting off.
    default_thinking: Option<ThinkingConfig>,
    /// Parent's inference speed mode; stored with the start of a
    /// sub-agent's run and propagated to spawned sub-agents.
    speed: Option<Speed>,
    /// Shared registry the parent agent uses to retain spawned
    /// sub-agents. Cloned from the parent so [`Self::spawn_agent`]
    /// inserts the new handle into the same map the binary resolves
    /// continuations against.
    sub_agent_registry: SubAgentRegistry,
    /// Shared background-task registry, cloned from the parent so
    /// tasks started by this tool call (and by spawned sub-agents)
    /// land in the same map the binary observes.
    task_registry: TaskRegistry,
    /// Main-only capability borrowed by goal tools.
    goal_control: Option<goal::GoalControl>,
    goal_revision: u64,
    /// Id of the tool call this wrapper was built for. Captured on the
    /// [`TaskEventSink`] so task lifecycle events correlate with the
    /// originating transcript cell.
    call_id: String,
    /// Name of the tool call this wrapper was built for. Stamped onto
    /// [`AgentEvent::ToolExecutionUpdate`] events so they carry the
    /// same `tool` / `args` correlation fields as the bracketing
    /// `ToolExecutionStart` / `ToolExecutionEnd`.
    tool_name: String,
    /// Validated input passed to the tool call, stamped onto
    /// [`AgentEvent::ToolExecutionUpdate`] events alongside `tool_name`.
    tool_args: serde_json::Value,
}

impl SessionContextWrapper {
    fn sub_agents(&self) -> SubAgentBuilder {
        SubAgentBuilder {
            notification_presenter: self.notification_presenter,
            session_state: self.session_state.clone(),
            bus: self.parent_bus.clone(),
            store: Arc::clone(&self.store),
            task_registry: self.task_registry.clone(),
        }
    }

    fn started_task(
        &self,
        id: TaskId,
        kind: TaskKind,
        label: String,
        output: Arc<dyn TaskOutputSource>,
    ) -> StartedTask {
        // The owner comes from `agent_id()` rather than the field, so
        // the identity that owns a task and the identity the `task_*`
        // tools authorize against are one expression and cannot drift
        // apart.
        let owner = self.agent_id();
        let (id, cancel, driver) = self.task_registry.register_driver_as(
            id,
            owner,
            self.call_id.clone(),
            kind,
            label.clone(),
            output,
        );
        let events = TaskEventSink::new(
            self.parent_bus.clone(),
            self.task_registry.clone(),
            owner,
            id,
            self.call_id.clone(),
            label,
        );
        StartedTask {
            id,
            cancel,
            events,
            driver,
        }
    }

    fn spawn_child<'b>(
        &'b mut self,
        task: String,
        mode: SpawnMode,
        config: Option<tool::SpawnAgentConfig>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<SpawnResult, BoxError>> + Send + 'b>,
    > {
        Box::pin(async move {
            let restrict_tools = config.is_some();
            let config = config.unwrap_or_else(|| tool::SpawnAgentConfig {
                provider: Arc::clone(&self.provider),
                model_info: Arc::clone(&self.model_info),
                stream_options: self.stream_options.clone(),
                thinking: self.default_thinking.clone(),
                speed: self.speed.clone(),
                thinking_display: String::new(),
                tools: self
                    .sub_agent_tools
                    .iter()
                    .filter(|tool| !tool.runs_child_agent)
                    .cloned()
                    .collect(),
                system_prompt_suffix: String::new(),
            });
            // A call that had not started when its turn was cancelled
            // starts no run.
            if self.cancellation.is_cancelled() {
                return Err("cancelled by user".into());
            }
            // A refused allocation must leave no child thread to recover.
            let task_id = if matches!(mode, SpawnMode::Background) {
                Some(self.task_registry.allocate()?)
            } else {
                None
            };
            // Get the next agent ID
            let agent_id = self.session_state.next_sub_agent_id();

            // Store the start of the run, which starts the child's
            // thread, before the child exists. A reader groups the
            // child's transcript under the parent's tool call by it.
            // The bundle identity it carries mirrors the selected bundle,
            // which is exactly what the child is built from below.
            let start = store::SubAgentStart {
                child: agent_id,
                task: task.clone(),
                tool_name: self.tool_name.clone(),
                call_id: Some(self.call_id.clone()),
                background: matches!(mode, SpawnMode::Background),
                settings: AgentSettings {
                    context_window: config.model_info.context_window,
                    provider: config.model_info.provider.clone(),
                    model_id: config.model_info.id.clone(),
                    thinking: aj_models::thinking_config_name(config.thinking.as_ref()).to_string(),
                    thinking_display: config.thinking_display.clone(),
                    speed: aj_models::speed_name(config.speed.as_ref()).to_string(),
                    verbosity: aj_models::verbosity_name(config.stream_options.verbosity)
                        .to_string(),
                },
            };
            let started = self.store.sub_agent_start(&start).await;
            started.map_err(store::Refused)?;

            // The child's transcript starts empty: the prompt the tool
            // invoked us with is appended as the first user message inside
            // `run_single_turn`.
            let mut sub_agent = self.sub_agents().build(SubAgentConfig {
                agent_id,
                restrict_tools,
                bundle: config,
                system_prompt: self.assembled_system_prompt.clone(),
                disabled_tools: self.disabled_tools.clone(),
                block_images: self.block_images,
                code_mode: self.code_mode_requested,
                transcript: Vec::new(),
                code_mode_store: BTreeMap::new(),
            });

            // Foreground assignment ownership survives an interrupted turn.
            // Background work must outlive the parent's turn, so it hangs off the
            // background task's token instead: `task_stop`, the TUI's
            // kill action, cancellation aimed at this sub-agent, and
            // shutdown all reach the run through it. Cancelling the
            // parent's turn deliberately does not.
            let foreground = matches!(mode, SpawnMode::Blocking)
                .then(|| ForegroundAssignment::new(&self.cancellation));
            let mut assignment_guard = foreground
                .as_ref()
                .map(|(assignment, _)| assignment::AssignmentGuard::new(Arc::clone(assignment)));
            let background = match mode {
                SpawnMode::Blocking => {
                    let assignment = &foreground.as_ref().expect("foreground assignment").0;
                    sub_agent.set_cancellation(assignment.initial_token());
                    sub_agent.assignment = Some(Arc::clone(assignment));
                    None
                }
                SpawnMode::Background => {
                    let output = Arc::new(AgentTaskOutput::default());
                    let output_dyn: Arc<dyn TaskOutputSource> =
                        Arc::<AgentTaskOutput>::clone(&output);
                    let kind = TaskKind::Agent {
                        agent_id,
                        task: task.clone(),
                    };
                    let started = self.started_task(
                        task_id.expect("background allocation committed"),
                        kind.clone(),
                        format!("agent {agent_id}"),
                        output_dyn,
                    );
                    sub_agent.set_cancellation(started.cancel.clone());
                    Some((started, kind, output))
                }
            };

            if let Some((started, kind, _)) = &background {
                let task_id = started.id;
                let kind = kind.clone();
                let owner = started.events.owner();
                let label = started.events.label().to_string();
                sub_agent.set_run_notification(move |outcome| {
                    let report = delivered_report(outcome.conclusion, &outcome.text);
                    let mut notice = TaskNotice {
                        owner,
                        task_id,
                        kind: kind.clone(),
                        label: label.clone(),
                        status: TaskStatus::Exited(Some(0)),
                        body: format!("Background task #{task_id} finished: {label} — {report}"),
                    }
                    .to_message();
                    notice.set_id(interrupted_run_notice(agent_id).id().to_owned());
                    notice
                });
            }

            // Retain the sub-agent in the shared registry (both
            // modes) so the binary can drive later continuations.
            let shared: SharedAgent = Arc::new(tokio::sync::Mutex::new(sub_agent));
            self.sub_agent_registry
                .inner
                .lock()
                .expect("registry mutex poisoned")
                .insert(
                    agent_id,
                    RetainedAgent {
                        agent: Arc::clone(&shared),
                        assignment: foreground
                            .as_ref()
                            .map(|(assignment, _)| Arc::clone(assignment)),
                    },
                );

            // The registry insertion, retained sub-agent, and driver spawn are
            // one synchronous ownership handoff. If this future is dropped
            // before the spawn, TaskDriverRegistration settles the entry as
            // killed. Once spawned, the driver owns all task lifecycle
            // emissions: `TaskStart` first, then `TaskEnd`. That
            // first emit races this future's own return, so `TaskStart` may land
            // before or after the spawn's `ToolExecutionEnd`.
            if let Some((started, kind, output)) = background {
                let StartedTask {
                    id,
                    cancel,
                    events,
                    driver,
                } = started;
                driver.spawn(drive_background_agent(BackgroundAgentRun {
                    shared,
                    task,
                    kind,
                    agent_id,
                    task_id: id,
                    parent: self.agent_id,
                    store: Arc::clone(&self.store),
                    cancel,
                    events,
                    output,
                }));
                return Ok(SpawnResult::Started {
                    agent_id,
                    task_id: id,
                });
            }

            // Every turn settles the same assignment. An aborted turn leaves
            // its caller waiting while ordinary prompts or wakes can continue
            // the retained child.
            //
            // A cancel of this call's turn does not drop this future (see
            // `ToolRunner::run_with`). The child's turn sees the cancel
            // through its token and ends as any cancelled turn does, with
            // its open tool calls answered and its turn stored as stopped.
            let _ = shared.lock().await.run_single_turn(task).await;
            let (assignment, reply) = foreground.expect("blocking assignment");
            let mut result = assignment.wait(reply).await;
            if result.is_err() && assignment.is_cancelled() {
                // A continuation can finish its commit while the caller is
                // reacting to cancellation. Join it before deciding failure.
                let child = shared.lock().await;
                if let Some(committed) = &child.committed_report {
                    result = Ok(committed.clone());
                }
            }

            // Success was committed by the child. A failed call has no final
            // successful response to carry its run end.
            if let Err(error) = &result {
                assignment.cancel();
                self.store
                    .sub_agent_end(
                        self.agent_id,
                        agent_id,
                        SubAgentConclusion::Failed,
                        &format!("sub-agent failed: {error:#}"),
                        None,
                    )
                    .await
                    .map_err(store::Refused)?;
            }
            if let Some(guard) = &mut assignment_guard {
                guard.settled();
            }

            // Surface the freshly-allocated sub-agent id alongside
            // the child's final assistant text and how it concluded.
            // Errors still propagate via `?` so the agent runtime keeps
            // synthesizing a generic tool-error result for failed
            // spawns.
            result.map(|r| {
                SpawnResult::Completed(SpawnedAgent {
                    agent_id,
                    report: r.text,
                    conclusion: r.conclusion,
                })
            })
        })
    }
}

impl ToolContext for SessionContextWrapper {
    fn request_wait(&self) -> Result<(), BoxError> {
        let mut state = self.session_state.lock();
        if self.agent_id != AgentId::Main || !state.wait_enabled {
            return Err("Waiting is unavailable outside the hosted main agent.".into());
        }
        state.wait_requested = true;
        Ok(())
    }

    fn goal(&self, action: goal::GoalAction) -> goal::GoalFuture {
        if self.agent_id == AgentId::Main {
            if let Some(control) = &self.goal_control {
                return control(action, self.cancellation.clone(), self.goal_revision);
            }
        }
        Box::pin(async { Err(goal::GoalError::Unsupported) })
    }

    fn working_directory(&self) -> PathBuf {
        self.session_state.working_directory()
    }

    fn session_env(&self) -> BTreeMap<String, String> {
        self.session_state.session_env()
    }

    fn spawn_agent<'b>(
        &'b mut self,
        task: String,
        mode: SpawnMode,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<SpawnResult, BoxError>> + Send + 'b>,
    > {
        self.spawn_child(task, mode, None)
    }

    fn spawn_configured_agent<'b>(
        &'b mut self,
        task: String,
        mode: SpawnMode,
        config: tool::SpawnAgentConfig,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<SpawnResult, BoxError>> + Send + 'b>,
    > {
        self.spawn_child(task, mode, Some(config))
    }

    fn emit_update<'b>(
        &'b mut self,
        partial: ToolDetails,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'b>> {
        let event = AgentEvent::ToolExecutionUpdate {
            agent_id: self.agent_id,
            call_id: self.call_id.clone(),
            tool: self.tool_name.clone(),
            args: self.tool_args.clone(),
            partial,
            // Bash (the only tool that emits updates today) streams
            // ToolDetails snapshots without partial wire content; an
            // empty slice keeps the event cheap to clone across the bus.
            content: Arc::from(Vec::<UserContent>::new()),
        };
        let bus = self.parent_bus.clone();
        Box::pin(async move { bus.emit(event).await })
    }

    fn cancellation(&self) -> CancellationToken {
        self.cancellation.clone()
    }

    fn task_registry(&self) -> TaskRegistry {
        self.task_registry.clone()
    }

    fn agent_id(&self) -> AgentId {
        self.agent_id
    }

    fn start_background_task(
        &mut self,
        kind: TaskKind,
        label: String,
        output: Arc<dyn TaskOutputSource>,
    ) -> Result<StartedTask, crate::BoxError> {
        let id = self.task_registry.allocate()?;
        Ok(self.started_task(id, kind, label, output))
    }
}

/// [`TaskOutputSource`] for agent-backed background tasks.
///
/// Agent runs have no process streams to tail; the only output is the
/// final report, which the driver stores here right before flipping
/// the task terminal so a terminal task read always sees it.
#[derive(Default)]
struct AgentTaskOutput {
    report: StdMutex<Option<String>>,
}

impl AgentTaskOutput {
    fn set_report(&self, report: String) {
        *self
            .report
            .lock()
            .expect("agent task output mutex poisoned") = Some(report);
    }
}

impl TaskOutputSource for AgentTaskOutput {
    fn snapshot(&self) -> TaskRead {
        TaskRead {
            report: self
                .report
                .lock()
                .expect("agent task output mutex poisoned")
                .clone(),
            ..TaskRead::default()
        }
    }
}

/// Everything the detached driver of a background agent spawn needs,
/// moved off [`SessionContextWrapper::spawn_agent`] into
/// [`drive_background_agent`].
struct BackgroundAgentRun {
    shared: SharedAgent,
    task: String,
    kind: TaskKind,
    agent_id: usize,
    task_id: TaskId,
    parent: AgentId,
    store: Arc<dyn SessionStore>,
    cancel: CancellationToken,
    events: TaskEventSink,
    output: Arc<AgentTaskOutput>,
}

/// Run the child and publish its committed outcome as terminal task status.
/// Success commits in the child. Failure without a successful response is
/// committed here. Host loss leaves unfinished runs for recovery.
async fn drive_background_agent(run: BackgroundAgentRun) {
    let BackgroundAgentRun {
        shared,
        task,
        kind,
        agent_id,
        task_id,
        parent,
        store,
        cancel,
        events,
        output,
    } = run;

    events.started(kind.clone()).await;

    let result = shared.lock().await.run_single_turn(task).await;

    // A token that fired without a kill is the session ending under the
    // run. The run is then left as a host that died leaves it: without an
    // end record, for the next open to preserve for Continue. A run that completed before
    // the token fired still ends as completed below.
    if result.is_err() && cancel.is_cancelled() && !events.kill_requested() {
        return;
    }

    let (status, report_text) = match result {
        Ok(outcome) => (
            TaskStatus::Exited(Some(0)),
            Some(delivered_report(outcome.conclusion, &outcome.text)),
        ),
        Err(error) => {
            let report = format!("sub-agent failed: {error:#}");
            let killed = cancel.is_cancelled();
            let status = if killed {
                TaskStatus::Killed
            } else {
                TaskStatus::Exited(Some(1))
            };
            let outcome_text = if killed { "killed" } else { &report };
            let label = events.label().to_string();
            let mut notification = TaskNotice {
                owner: events.owner(),
                task_id,
                kind,
                label: label.clone(),
                status,
                body: format!("Background task #{task_id} finished: {label} — {outcome_text}"),
            }
            .to_message();
            notification.set_id(interrupted_run_notice(agent_id).id().to_owned());
            if let Err(error) = store
                .sub_agent_end(
                    parent,
                    agent_id,
                    SubAgentConclusion::Failed,
                    &report,
                    Some(&notification),
                )
                .await
            {
                tracing::warn!(task_id, "could not end the sub-agent's run: {error:#}");
                return;
            }
            (status, (!killed).then_some(report))
        }
    };

    // Store the report before the status flips terminal so a
    // terminal task read never observes a finished task
    // without its report. A killed run stores none: the status line
    // already says everything.
    if let Some(text) = report_text {
        output.set_report(text);
    }
    events.publish_end(status).await;
}

/// Extract the terminal report of a completed sub-agent turn. The caller must
/// establish that the turn finished successfully, not while awaiting tools.
/// Sub-agents must not install early-stop hooks: their successful turns must
/// reach a final response with no tool calls.
pub fn sub_agent_outcome(transcript: &[AgentMessage]) -> Result<SubAgentOutcome, BoxError> {
    // Extract the last assistant message text from the
    // sub-agent's own transcript.
    let last_assistant = transcript
        .iter()
        .rev()
        .find_map(|m| match m.as_stored_wire() {
            Some(Message::Assistant(a)) => Some(a),
            _ => None,
        })
        .ok_or("sub-agent produced no assistant text output")?;

    let last_assistant_text: String = last_assistant
        .content
        .iter()
        .filter_map(|c| match c {
            AssistantContent::Text(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect();

    // A provider can report ToolUse without parsed calls. The loop ends
    // successfully on any response with no calls; only Length degrades it.
    let conclusion = match last_assistant.stop_reason {
        StopReason::Length => SubAgentConclusion::Truncated,
        _ => SubAgentConclusion::Completed,
    };

    Ok(SubAgentOutcome {
        text: last_assistant_text,
        conclusion,
    })
}

/// Inspect a freshly-seeded transcript for `tool_call` blocks that
/// never received a matching `tool_result`. This is the in-memory
/// counterpart of `aj_session::repair_interrupted_tool_uses`: the
/// binary calls the session-side helper to write recovery entries
/// to disk, then re-seeds the agent; if the binary instead seeds
/// without repairing, [`scan_dangling_tool_uses`] surfaces the
/// invariant violation here. Used by the agent's tests; not part
/// of the run-time path.
#[cfg(test)]
fn scan_dangling_tool_uses(transcript: &[AgentMessage]) -> std::collections::HashSet<String> {
    let mut used: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut resolved: std::collections::HashSet<String> = std::collections::HashSet::new();
    for msg in transcript {
        match msg.as_stored_wire() {
            Some(Message::Assistant(a)) => {
                for c in &a.content {
                    if let AssistantContent::ToolCall(tc) = c {
                        used.insert(tc.id.clone());
                    }
                }
            }
            Some(Message::ToolResult(tr)) => {
                resolved.insert(tr.tool_call_id.clone());
            }
            _ => {}
        }
    }
    used.difference(&resolved).cloned().collect()
}

/// Error returned from [`Agent::prompt`] / [`Agent::continue_turn`] /
/// [`Agent::run_single_turn`].
///
/// `Recoverable` errors (model API failures, malformed streaming
/// responses, etc.) are surfaced to the user so they can retry or
/// rephrase, rather than aborting the program. `Fatal` errors bubble
/// out so the user gets a clean exit instead of silently looping.
/// `Aborted` mirrors `Recoverable` from the binary's perspective —
/// the session stays alive and the user can re-prompt — but
/// distinguishes "the user cancelled this turn" from "the model
/// returned an error".
#[derive(Debug, thiserror::Error)]
pub enum TurnError {
    /// An ephemeral error encountered while talking to the model.
    /// The transcript is in a consistent state and the user can
    /// retry by submitting another message.
    #[error("{0}")]
    Recoverable(BoxError),
    /// A persistent failure: the session's store refused or failed a
    /// write, the goal's admission of an inference failed, the Code Mode
    /// runtime could not be stopped, or an internal invariant was
    /// violated. Announcing an event is never one: the bus cannot fail.
    /// Bubble out to the top level.
    #[error(transparent)]
    Fatal(BoxError),
    /// The current turn was cancelled via the agent's
    /// [`CancellationToken`]. Before returning the agent has already
    /// stored the synthetic
    /// `AssistantMessage { stop_reason: Aborted }` and
    /// any `is_error: true` tool results needed to keep
    /// the transcript internally consistent, so callers can treat
    /// this exactly like `Recoverable` and continue the session.
    #[error("turn aborted by client")]
    Aborted,
}

impl From<BoxError> for TurnError {
    fn from(e: BoxError) -> Self {
        TurnError::Fatal(e)
    }
}

/// Map the agent / binary's [`ThinkingConfig`] policy onto the
/// unified [`ThinkingLevel`] the [`Provider`] trait consumes.
///
/// The mapping is one-to-one: what the user sets is what the provider
/// receives. Levels a model can't honour are rejected by the provider
/// (see [`aj_models::registry::validate_thinking_level`]) rather than
/// silently downgraded here.
fn thinking_config_to_level(level: Option<&ThinkingConfig>) -> ThinkingLevel {
    match level {
        None => ThinkingLevel::Off,
        Some(ThinkingConfig::Minimal) => ThinkingLevel::Minimal,
        Some(ThinkingConfig::Low) => ThinkingLevel::Low,
        Some(ThinkingConfig::Medium) => ThinkingLevel::Medium,
        Some(ThinkingConfig::High) => ThinkingLevel::High,
        Some(ThinkingConfig::XHigh) => ThinkingLevel::XHigh,
        Some(ThinkingConfig::Max) => ThinkingLevel::Max,
    }
}

/// Build the canonical `is_error: true` [`ToolOutcome`] used when a
/// tool's `execute()` future is cancelled mid-flight, or when a
/// later tool in the same batch never got a chance to start. It is
/// the only result a cancelled call gets: no tool reports its own
/// cancel. The structured `details` carry the same string as the text
/// body.
fn cancelled_tool_outcome(tool_name: &str) -> ToolOutcome {
    let body = format!("{tool_name}: cancelled by user");
    ToolOutcome {
        structured_content: None,
        content: vec![UserContent::text(body.clone())],
        details: ToolDetails::Text {
            summary: format!("{tool_name}: cancelled"),
            body,
        },
        is_error: true,
    }
}

/// One pending tool call from an assistant message:
/// `(call_id, tool_name, arguments)`.
type PendingToolCall = (String, String, serde_json::Value);

/// Outcome of [`Agent::run_tool_call`]: the produced result plus
/// whether the call was cancelled before it could finish. The result
/// is finalized (stored, announced, taken into the transcript) by the
/// caller when the call yields it.
struct RunToolResult {
    call_id: String,
    tool_name: String,
    outcome: ToolOutcome,
    aborted: bool,
}

/// Partition a round's tool calls into contiguous concurrency groups.
///
/// A maximal contiguous sequence of tools for which `is_parallel` returns
/// `true` forms one group that runs concurrently; every other tool —
/// serial, or unknown to `is_parallel` — is its own singleton group
/// and acts as a barrier. Order is preserved, so a serial tool never
/// overlaps the parallel groups on either side of it.
fn group_tool_calls(
    calls: Vec<PendingToolCall>,
    is_parallel: impl Fn(&str) -> bool,
) -> Vec<Vec<PendingToolCall>> {
    let mut groups: Vec<Vec<PendingToolCall>> = Vec::new();
    // Whether the previous call extended a parallel group we can keep
    // appending to. A serial call leaves this false, so it both stands
    // alone and breaks the sequence after it.
    let mut extend_previous = false;
    for call in calls {
        let parallel = is_parallel(&call.1);
        if parallel && extend_previous {
            groups
                .last_mut()
                .expect("extend_previous implies a previous group")
                .push(call);
        } else {
            groups.push(vec![call]);
        }
        extend_previous = parallel;
    }
    groups
}

/// Maximum number of tool calls one round runs concurrently.
///
/// `AJ_MAX_TOOL_CONCURRENCY` overrides the default when set to a
/// positive integer. The cap guards against a model emitting a large
/// fan-out that would exhaust file descriptors or provider rate
/// limits. Groups run one at a time, so this also bounds an agent's
/// total in-flight tool work per round.
fn max_tool_concurrency() -> usize {
    const DEFAULT: usize = 8;
    std::env::var("AJ_MAX_TOOL_CONCURRENCY")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(DEFAULT)
}

#[cfg(test)]
mod event_protocol_tests {
    //! Snapshot the event protocol the agent emits on its bus.
    //!
    //! The bus is the agent's only output channel. These tests pin the event
    //! sequence for known-shape turns so subsequent commits cannot
    //! silently regress the protocol; the agent runs in isolation
    //! (no log, no UI), with a scripted model, and the test
    //! observes events directly.

    use std::sync::{Arc, Mutex};

    use aj_models::ThinkingConfig;
    use aj_models::provider::Provider;
    use aj_models::registry::{InputModality, ModelCost, ModelInfo};
    use aj_models::scripted::{ExhaustedBehavior, ProviderScript, ScriptedProvider};
    use aj_models::streaming::{AssistantMessageEvent, AssistantMessageEventStream, DoneReason};
    use aj_models::types::{
        AssistantContent, AssistantMessage, Context, Message, SimpleStreamOptions, Speed,
        StopReason, StreamOptions, TextContent, ThinkingLevel, ToolCall, Usage, UsageCost,
        UserMessage,
    };
    use tokio_util::sync::CancellationToken;

    use crate::bus::{SubscriptionHandle, listener_from_sync};
    use crate::events::{AgentEvent, AgentId, SubAgentConclusion};
    use crate::message::{AgentMessage, TaskNotification, TaskNotificationKind, TaskOutcome};
    use crate::store::{MemoryStore, SessionStore, Stored};
    use crate::tool::{
        ErasedToolDefinition, TaskId, TaskKind, TaskNotice, TaskStatus, ToolContext,
        ToolDefinition, ToolDetails, ToolOutcome,
    };
    use crate::{Agent, AgentSeed, SubAgentRegistry, TaskRegistry, tool};

    /// Trivial tool that returns a fixed string. Implements the
    /// [`ToolDefinition`] trait so the test exercises the same
    /// driving path the production builtins go through.
    #[derive(Clone)]
    struct PingTool;

    #[derive(serde::Deserialize, schemars::JsonSchema)]
    struct PingInput {}

    impl ToolDefinition for PingTool {
        type Input = PingInput;

        fn name(&self) -> &'static str {
            "ping"
        }

        fn description(&self) -> &'static str {
            "Test tool"
        }

        async fn execute(
            &self,
            _ctx: &mut dyn ToolContext,
            _input: PingInput,
        ) -> Result<ToolOutcome, crate::BoxError> {
            Ok(ToolOutcome {
                structured_content: None,
                content: vec![aj_models::types::UserContent::text("pong".to_string())],
                details: ToolDetails::Text {
                    summary: "ping".to_string(),
                    body: "pong".to_string(),
                },
                is_error: false,
            })
        }
    }

    /// Tool that emits a single progress snapshot through
    /// [`ToolContext::emit_update`] before returning. Lets the protocol
    /// tests pin that a foreground tool's progress reaches the bus as a
    /// `ToolExecutionUpdate` ahead of the terminal `ToolExecutionEnd`.
    #[derive(Clone)]
    struct ProgressTool;

    #[derive(serde::Deserialize, schemars::JsonSchema)]
    struct ProgressInput {}

    impl ToolDefinition for ProgressTool {
        type Input = ProgressInput;

        fn name(&self) -> &'static str {
            "progress"
        }

        fn description(&self) -> &'static str {
            "Test tool that emits a progress update"
        }

        async fn execute(
            &self,
            ctx: &mut dyn ToolContext,
            _input: ProgressInput,
        ) -> Result<ToolOutcome, crate::BoxError> {
            ctx.emit_update(ToolDetails::Text {
                summary: "working".to_string(),
                body: "halfway".to_string(),
            })
            .await;
            Ok(ToolOutcome {
                structured_content: None,
                content: vec![aj_models::types::UserContent::text("done".to_string())],
                details: ToolDetails::Text {
                    summary: "progress".to_string(),
                    body: "done".to_string(),
                },
                is_error: false,
            })
        }
    }

    /// Identity stamped on every scripted [`AssistantMessage`] in this
    /// module. Matches what [`ScriptedProvider`]'s demos use so the
    /// agent's TUI listeners and the journal see a coherent provider
    /// identity even in tests.
    const SCRIPT_API: &str = "scripted";
    const SCRIPT_PROVIDER: &str = "scripted";
    const SCRIPT_MODEL: &str = "scripted";

    /// Build a [`ModelInfo`] mirroring what [`ScriptedProvider`] stamps
    /// onto every emitted [`AssistantMessage`] partial. The agent
    /// reads identity off this struct for the TUI footer and the
    /// model selector; the values are only checked for "matches
    /// what the provider claims", so any consistent triple works.
    fn scripted_model_info() -> ModelInfo {
        ModelInfo {
            custom_auth: None,
            provider_name: None,
            supports_tools: true,
            output: vec![aj_models::registry::InputModality::Text],
            id: SCRIPT_MODEL.to_string(),
            name: SCRIPT_MODEL.to_string(),
            family: None,
            api: SCRIPT_API.to_string(),
            provider: SCRIPT_PROVIDER.to_string(),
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

    /// Build a finalized [`AssistantMessage`] with a single tool_call
    /// block, stop_reason = `ToolUse`.
    fn finalize_tool_use(tool_use_id: &str, tool_name: &str) -> AssistantMessage {
        AssistantMessage {
            content: vec![AssistantContent::ToolCall(ToolCall {
                is_raw: false,
                id: tool_use_id.to_string(),
                name: tool_name.to_string(),
                arguments: serde_json::json!({}),
            })],
            api: SCRIPT_API.to_string(),
            provider: SCRIPT_PROVIDER.to_string(),
            model: SCRIPT_MODEL.to_string(),
            account: None,
            response_id: Some("test-msg-1".to_string()),
            usage: Default::default(),
            stop_reason: StopReason::ToolUse,
            error: None,
            timestamp: 0,
        }
    }

    /// Build a finalized [`AssistantMessage`] with a single text
    /// block, stop_reason = `Stop`.
    fn finalize_text(text: &str) -> AssistantMessage {
        AssistantMessage {
            content: vec![AssistantContent::Text(TextContent {
                text: text.to_string(),
                text_signature: None,
            })],
            api: SCRIPT_API.to_string(),
            provider: SCRIPT_PROVIDER.to_string(),
            model: SCRIPT_MODEL.to_string(),
            account: None,
            response_id: Some("test-msg-2".to_string()),
            usage: Default::default(),
            stop_reason: StopReason::Stop,
            error: None,
            timestamp: 0,
        }
    }

    /// Build an [`AssistantMessageEvent`] script for a single inference
    /// that finalizes on the given message. The pair `Start + Done`
    /// matches the minimum-protocol shape: a stream begins with
    /// `Start` and terminates with `Done`, with no per-block streaming
    /// in between. The agent's match arm treats `Start` as a no-op and
    /// drives all rendering off the finalized message blocks, so the
    /// resulting bus events are independent of intermediate block
    /// streaming — exactly the shape these locked-protocol tests want
    /// to pin.
    fn finalize_script(message: AssistantMessage) -> Vec<AssistantMessageEvent> {
        let reason = match message.stop_reason {
            StopReason::Stop => DoneReason::Stop,
            StopReason::Length => DoneReason::Length,
            StopReason::ToolUse => DoneReason::ToolUse,
            other => panic!(
                "finalize_script: unexpected non-success stop reason {other:?}; \
                 use ScriptedProvider's error path for error/aborted cases"
            ),
        };
        vec![
            AssistantMessageEvent::Start {
                partial: message.clone(),
            },
            AssistantMessageEvent::Done { reason, message },
        ]
    }

    /// Build a script that simulates a provider acknowledging cancellation
    /// by emitting an `Error { reason: Aborted, ... }` terminal carrying a
    /// partial message with `stop_reason = Aborted` and
    /// `error.category = Aborted`. Mirrors the actual provider behaviour
    /// when `StreamOptions::cancel` fires mid-stream so the agent's
    /// error-category branch in `execute_turn` sees the same shape it
    /// does in production.
    fn aborted_script(mut partial: AssistantMessage) -> Vec<AssistantMessageEvent> {
        use aj_models::streaming::ErrorReason;
        use aj_models::types::{AssistantError, ErrorCategory};
        partial.stop_reason = StopReason::Aborted;
        partial.error = Some(AssistantError::new(
            ErrorCategory::Aborted,
            "client cancelled the request",
        ));
        vec![
            AssistantMessageEvent::Start {
                partial: partial.clone(),
            },
            AssistantMessageEvent::Error {
                reason: ErrorReason::Aborted,
                error: partial,
            },
        ]
    }

    /// Build a script whose terminal event is a retryable transient
    /// `Error` — the shape a provider emits for a stream that dropped
    /// before its terminal frame (a truncated response, via
    /// `AssistantMessageEvent::truncated`).
    /// The agent's retry layer should re-issue the request rather than
    /// surface this as a finished answer.
    fn transient_error_script() -> Vec<AssistantMessageEvent> {
        use aj_models::streaming::ErrorReason;
        use aj_models::types::{AssistantError, ErrorCategory};
        let mut partial = AssistantMessage::empty();
        partial.api = SCRIPT_API.to_string();
        partial.provider = SCRIPT_PROVIDER.to_string();
        partial.model = SCRIPT_MODEL.to_string();
        partial.stop_reason = StopReason::Error;
        partial.error = Some(AssistantError::new(
            ErrorCategory::Transient,
            "stream ended without a terminal event",
        ));
        vec![
            AssistantMessageEvent::Start {
                partial: partial.clone(),
            },
            AssistantMessageEvent::Error {
                reason: ErrorReason::Error,
                error: partial,
            },
        ]
    }

    /// Build a script whose terminal event is a non-retryable
    /// context-overflow `Error`. The agent surfaces it after a single
    /// inference (no retry), so a turn driven against it errors out
    /// while retaining the message as `last_assistant`.
    fn overflow_error_script() -> Vec<AssistantMessageEvent> {
        use aj_models::streaming::ErrorReason;
        use aj_models::types::{AssistantError, ErrorCategory};
        let mut partial = AssistantMessage::empty();
        partial.api = SCRIPT_API.to_string();
        partial.provider = SCRIPT_PROVIDER.to_string();
        partial.model = SCRIPT_MODEL.to_string();
        partial.stop_reason = StopReason::Error;
        partial.error = Some(AssistantError::new(
            ErrorCategory::ContextOverflow,
            "prompt is too long: 250000 tokens > 200000 maximum",
        ));
        vec![
            AssistantMessageEvent::Start {
                partial: partial.clone(),
            },
            AssistantMessageEvent::Error {
                reason: ErrorReason::Error,
                error: partial,
            },
        ]
    }

    /// Compact, comparable representation of an [`AgentEvent`] for
    /// snapshot assertions. We don't `derive(PartialEq)` on the
    /// real enum because some payloads (e.g. an `AssistantMessage`)
    /// don't implement
    /// `PartialEq` cleanly, and a label per variant keeps test
    /// failures readable.
    #[derive(Debug, Clone, PartialEq, Eq)]
    enum EventLabel {
        AgentStart(AgentId),
        AgentEnd(AgentId),
        Notice(AgentId, String),
        Warning(AgentId, String),
        Error(AgentId, String),
        ToolExecutionStart {
            agent_id: AgentId,
            call_id: String,
            tool: String,
        },
        ToolExecutionEnd {
            agent_id: AgentId,
            call_id: String,
            tool: String,
            is_error: bool,
        },
        SubAgentStart {
            child: AgentId,
            task: String,
        },
        SubAgentEnd {
            parent: AgentId,
            child: AgentId,
        },
        StreamRetry(AgentId, u32),
        /// A response's stream began.
        MessageStart(AgentId),
        /// A message the agent stored, read off the test's store. `kind`
        /// records the inner wire-message variant (`User` / `Assistant`
        /// / `ToolResult`) so test assertions stay legible.
        Stored {
            agent_id: AgentId,
            kind: &'static str,
        },
        /// `MessageUpdate` carrying an `AssistantMessageEvent`. The
        /// inner event kind (`text_delta`, `thinking_start`, …) is
        /// captured as a `&'static str` so the locked sequence
        /// remains comparable.
        MessageStream {
            agent_id: AgentId,
            event_kind: &'static str,
        },
        Other(&'static str),
    }

    /// The label of one thing an agent stored.
    fn stored_label(stored: &Stored) -> EventLabel {
        match stored {
            Stored::Message { agent, message } => EventLabel::Stored {
                agent_id: *agent,
                kind: agent_message_kind_label(message),
            },
            Stored::SubAgentStart(start) => EventLabel::SubAgentStart {
                child: AgentId::Sub(start.child),
                task: start.task.clone(),
            },
            Stored::SubAgentEnd { parent, child, .. } => EventLabel::SubAgentEnd {
                parent: *parent,
                child: AgentId::Sub(*child),
            },
            Stored::CodeMode { .. } => EventLabel::Other("CodeModeStore"),
        }
    }

    /// The messages stored in `store` so far, of every agent, in order.
    fn stored_messages(store: &MemoryStore) -> Vec<AgentMessage> {
        let messages = store.messages().into_iter();
        messages.map(|(_, message)| message).collect()
    }

    /// One thing a test saw an agent do: announce an event on its bus, or
    /// store something.
    #[derive(Debug, Clone)]
    enum Seen {
        Announced(AgentEvent),
        Stored(Stored),
    }

    impl Seen {
        /// The message, when this is a stored message.
        fn stored_message(&self) -> Option<&AgentMessage> {
            match self {
                Seen::Stored(Stored::Message { message, .. }) => Some(message),
                _ => None,
            }
        }

        /// The event, when this is an announcement.
        fn announced(&self) -> Option<&AgentEvent> {
            match self {
                Seen::Announced(event) => Some(event),
                Seen::Stored(_) => None,
            }
        }
    }

    /// Record everything `agent` announces and everything it stores into
    /// `store` in one list, in the order it happens.
    fn see(agent: &Agent, store: &MemoryStore) -> (SubscriptionHandle, Arc<Mutex<Vec<Seen>>>) {
        let seen: Arc<Mutex<Vec<Seen>>> = Arc::new(Mutex::new(Vec::new()));
        let stored = Arc::clone(&seen);
        store.watch(move |item| stored.lock().unwrap().push(Seen::Stored(item.clone())));
        let announced = Arc::clone(&seen);
        let handle = agent.subscribe(listener_from_sync(move |event| {
            let event = Seen::Announced(event.clone());
            announced.lock().unwrap().push(event);
        }));
        (handle, seen)
    }

    /// Record what `agent` announces and what it stores into `store` in
    /// one list, in the order it happens.
    fn observe_with(
        agent: &Agent,
        store: &MemoryStore,
    ) -> (SubscriptionHandle, Arc<Mutex<Vec<EventLabel>>>) {
        let recorded: Arc<Mutex<Vec<EventLabel>>> = Arc::new(Mutex::new(Vec::new()));
        let stored = Arc::clone(&recorded);
        store.watch(move |item| stored.lock().unwrap().push(stored_label(item)));
        let announced = Arc::clone(&recorded);
        let handle = agent.subscribe(listener_from_sync(move |event| {
            announced.lock().unwrap().push(label(event));
        }));
        (handle, recorded)
    }

    fn label(event: &AgentEvent) -> EventLabel {
        match event {
            AgentEvent::AgentStart { agent_id, .. } => EventLabel::AgentStart(*agent_id),
            AgentEvent::AgentEnd { agent_id, .. } => EventLabel::AgentEnd(*agent_id),
            AgentEvent::Notice { agent_id, text } => EventLabel::Notice(*agent_id, text.clone()),
            AgentEvent::Warning { agent_id, text } => EventLabel::Warning(*agent_id, text.clone()),
            AgentEvent::Error { agent_id, text } => EventLabel::Error(*agent_id, text.clone()),
            AgentEvent::ToolExecutionStart {
                agent_id,
                call_id,
                tool,
                ..
            } => EventLabel::ToolExecutionStart {
                agent_id: *agent_id,
                call_id: call_id.clone(),
                tool: tool.clone(),
            },
            AgentEvent::ToolExecutionEnd {
                agent_id,
                call_id,
                tool,
                is_error,
            } => EventLabel::ToolExecutionEnd {
                agent_id: *agent_id,
                call_id: call_id.clone(),
                tool: tool.clone(),
                is_error: *is_error,
            },
            AgentEvent::StreamRetry {
                agent_id, attempt, ..
            } => EventLabel::StreamRetry(*agent_id, *attempt),
            AgentEvent::MessageStart { agent_id } => EventLabel::MessageStart(*agent_id),
            AgentEvent::MessageUpdate {
                agent_id, event, ..
            } => EventLabel::MessageStream {
                agent_id: *agent_id,
                event_kind: assistant_event_kind_label(event),
            },
            AgentEvent::ToolExecutionUpdate { .. } => EventLabel::Other("ToolExecutionUpdate"),
            AgentEvent::QueueUpdate { .. } => EventLabel::Other("QueueUpdate"),
            AgentEvent::TaskStart { .. } => EventLabel::Other("TaskStart"),
            AgentEvent::TaskEnd { .. } => EventLabel::Other("TaskEnd"),
            AgentEvent::CompactionStart { .. } => EventLabel::Other("CompactionStart"),
            AgentEvent::CompactionProgress { .. } => EventLabel::Other("CompactionProgress"),
            AgentEvent::CompactionEnd { .. } => EventLabel::Other("CompactionEnd"),
        }
    }

    /// Return a stable `&'static str` for the wire-message kind
    /// inside an [`AgentMessage`] so the test labels stay readable.
    fn agent_message_kind_label(message: &crate::message::AgentMessage) -> &'static str {
        use crate::message::AgentMessageKind;
        match &message.kind {
            AgentMessageKind::Wire(Message::User(_)) => "User",
            AgentMessageKind::Wire(Message::Assistant(_)) => "Assistant",
            AgentMessageKind::Wire(Message::ToolResult(_)) => "ToolResult",
            AgentMessageKind::TaskNotification(_) => "TaskNotification",
            AgentMessageKind::InternalContext(_) => "InternalContext",
            AgentMessageKind::ToolActivity(_) => "ToolActivity",
        }
    }

    /// Return a stable `&'static str` for an `AssistantMessageEvent`
    /// variant.
    fn assistant_event_kind_label(
        event: &aj_models::streaming::AssistantMessageEvent,
    ) -> &'static str {
        use aj_models::streaming::AssistantMessageEvent::*;
        match event {
            Start { .. } => "start",
            TextStart { .. } => "text_start",
            TextDelta { .. } => "text_delta",
            TextEnd { .. } => "text_end",
            ThinkingStart { .. } => "thinking_start",
            ThinkingDelta { .. } => "thinking_delta",
            ThinkingEnd { .. } => "thinking_end",
            ToolCallStart { .. } => "tool_call_start",
            ToolCallDelta { .. } => "tool_call_delta",
            ToolCallEnd { .. } => "tool_call_end",
            Done { .. } => "done",
            Error { .. } => "error",
        }
    }

    /// An agent that stores into `store`, for a test that reads the
    /// store or makes it refuse. Its task registry has a store of its own.
    async fn start_sub_agent(agent: &mut Agent, child: usize) {
        agent
            .store
            .sub_agent_start(&crate::store::SubAgentStart {
                child,
                task: "test task".into(),
                tool_name: "agent".into(),
                call_id: None,
                background: false,
                settings: crate::events::AgentSettings {
                    context_window: agent.model_info.context_window,
                    provider: agent.model_info.provider.clone(),
                    model_id: agent.model_info.id.clone(),
                    thinking: "off".into(),
                    thinking_display: String::new(),
                    speed: "default".into(),
                    verbosity: "default".into(),
                },
            })
            .await
            .unwrap();
        agent.set_agent_id(AgentId::Sub(child));
    }

    fn build_agent_on(
        store: Arc<dyn SessionStore>,
        scripts: Vec<Vec<AssistantMessageEvent>>,
        tools: Vec<ErasedToolDefinition>,
    ) -> Agent {
        let scripts = scripts
            .into_iter()
            .map(ProviderScript::from_events)
            .collect();
        build_agent_from(store, TaskRegistry::default(), scripts, tools, Vec::new())
    }

    /// An agent and its task registry on one store, which is returned
    /// with them, so that a task's notification reaches the agent.
    fn build_agent_with_tasks(
        scripts: Vec<Vec<AssistantMessageEvent>>,
        tools: Vec<ErasedToolDefinition>,
    ) -> (Agent, TaskRegistry, MemoryStore) {
        let scripts = scripts
            .into_iter()
            .map(ProviderScript::from_events)
            .collect();
        let store = MemoryStore::default();
        let tasks = TaskRegistry::new(Arc::new(store.clone()));
        let agent = build_agent_from(
            Arc::new(store.clone()),
            tasks.clone(),
            scripts,
            tools,
            Vec::new(),
        );
        (agent, tasks, store)
    }

    fn build_agent(
        scripts: Vec<Vec<AssistantMessageEvent>>,
        tools: Vec<ErasedToolDefinition>,
    ) -> Agent {
        build_agent_with_transcript(scripts, tools, Vec::new())
    }

    fn build_agent_with_transcript(
        scripts: Vec<Vec<AssistantMessageEvent>>,
        tools: Vec<ErasedToolDefinition>,
        transcript: Vec<AgentMessage>,
    ) -> Agent {
        let scripts = scripts
            .into_iter()
            .map(ProviderScript::from_events)
            .collect();
        let store = MemoryStore::default();
        let tasks = TaskRegistry::new(Arc::new(store.clone()));
        build_agent_from(Arc::new(store), tasks, scripts, tools, transcript)
    }

    /// The agent every fixture here builds: the session store and the
    /// task registry it is given, and a provider that plays `scripts`.
    /// A [`ProviderScript`] can delay a step, for a child inference that
    /// stalls until it is cancelled for example.
    fn build_agent_from(
        store: Arc<dyn SessionStore>,
        tasks: TaskRegistry,
        scripts: Vec<ProviderScript>,
        tools: Vec<ErasedToolDefinition>,
        transcript: Vec<AgentMessage>,
    ) -> Agent {
        // Strict-mode scripted provider: panic if the agent runs more
        // inferences than the test scripted, which would indicate a
        // regression that adds an unexpected loop iteration.
        let provider: Arc<dyn Provider> =
            Arc::new(ScriptedProvider::new(scripts).on_exhausted(ExhaustedBehavior::Panic));
        let model_info = Arc::new(scripted_model_info());
        let mut agent = Agent::with_provider(
            std::env::temp_dir(),
            tools,
            Vec::new(),
            provider,
            model_info,
            StreamOptions::default(),
            None,
            store,
            tasks,
        );
        agent.seed_session(AgentSeed {
            transcript,
            assembled_system_prompt: Some("test system prompt".to_string()),
            ..AgentSeed::default()
        });
        agent
    }

    #[test]
    fn set_tools_replaces_wire_and_execution_catalogs_together() {
        let ping: ErasedToolDefinition = PingTool.into();
        let mut agent = build_agent(Vec::new(), vec![ping]);
        assert_eq!(agent.tools.len(), 1);
        assert!(agent.tool_definitions.contains_key("ping"));

        agent.set_tools(Vec::new());

        assert!(agent.tools.is_empty());
        assert!(agent.tool_definitions.is_empty());

        agent.set_tools(vec![PingTool.into()]);

        assert_eq!(agent.tool_names(), vec!["ping"]);
        assert!(agent.tool_definitions.contains_key("ping"));
    }

    #[test]
    fn reseed_transcript_replaces_in_memory_messages() {
        // Seed an agent with one user message, then reseed with a
        // different transcript and confirm `messages()` reflects the
        // replacement wholesale (no merge with the prior transcript).
        let mut agent = build_agent_with_transcript(
            vec![],
            vec![],
            vec![AgentMessage::wire(Message::User(UserMessage::text(
                "original",
            )))],
        );
        assert_eq!(agent.messages().len(), 1);

        let reduced = vec![
            AgentMessage::wire(Message::User(UserMessage::text("summary"))),
            AgentMessage::wire(Message::User(UserMessage::text("recent tail"))),
        ];
        agent.reseed_transcript(reduced);

        let messages = agent.messages();
        assert_eq!(messages.len(), 2);
        match messages[0].as_stored_wire().expect("wire message") {
            Message::User(u) => {
                assert_eq!(u.content.len(), 1);
                match &u.content[0] {
                    aj_models::types::UserContent::Text(t) => assert_eq!(t.text, "summary"),
                    other => panic!("expected text content, got {other:?}"),
                }
            }
            other => panic!("expected user message, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn complete_oneshot_is_bus_transcript_and_accumulator_silent() {
        let mut response = finalize_text("summary");
        response.usage = Usage {
            served_speed: None,
            input: 10,
            output: 20,
            cache_write: 30,
            cache_read: 40,
            total_tokens: 100,
            cost: UsageCost::default(),
        };
        let agent = build_agent(vec![finalize_script(response)], Vec::new());
        let events = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&events);
        let _subscription = agent.subscribe(listener_from_sync(move |event| {
            recorded.lock().unwrap().push(label(event));
        }));

        let result = agent
            .complete_oneshot(
                "summarize",
                "the conversation".to_string(),
                1_000,
                CancellationToken::new(),
            )
            .await
            .expect("one-shot response");

        assert_eq!(result.usage.input, 10);
        assert_eq!(result.usage.output, 20);
        assert_eq!(result.usage.cache_write, 30);
        assert_eq!(result.usage.cache_read, 40);
        assert!(
            events.lock().unwrap().is_empty(),
            "one-shot emitted an event"
        );
        assert!(
            agent.messages().is_empty(),
            "one-shot changed the transcript"
        );
        let accumulated = agent.accumulated_usage();
        assert_eq!(accumulated.total_tokens, 0, "one-shot changed accounting");
    }

    #[tokio::test]
    async fn account_usage_sums_assistant_and_compaction_spend() {
        let mut agent = build_agent(Vec::new(), Vec::new());
        let spend = |input, output, cache_write, cache_read, total_tokens, cost| Usage {
            served_speed: None,
            input,
            output,
            cache_write,
            cache_read,
            total_tokens,
            cost: UsageCost {
                total: cost,
                ..UsageCost::default()
            },
        };

        agent.account_usage(&spend(1, 2, 3, 4, 10, 0.5));
        let accumulated = agent.accumulated_usage();
        assert_eq!(
            (accumulated.input, accumulated.output),
            (1, 2),
            "the first spend is held before the next is added"
        );
        agent.account_usage(&spend(10, 20, 30, 40, 100, 1.5));
        let accumulated = agent.accumulated_usage();
        assert_eq!(
            (
                accumulated.input,
                accumulated.output,
                accumulated.cache_write,
                accumulated.cache_read
            ),
            (11, 22, 33, 44)
        );
        agent.account_usage(&spend(100, 200, 300, 400, 1_000, 2.5));

        let accumulated = agent.accumulated_usage();
        assert_eq!(accumulated.input, 111);
        assert_eq!(accumulated.output, 222);
        assert_eq!(accumulated.cache_write, 333);
        assert_eq!(accumulated.cache_read, 444);
        assert_eq!(accumulated.total_tokens, 1_110);
        assert!((accumulated.cost.total - 4.5).abs() < f64::EPSILON);
    }

    #[tokio::test]
    async fn run_single_turn_with_tool_call_emits_locked_protocol() {
        // Two scripted inferences:
        //   1. Tool call (id="tu-1", name="ping").
        //   2. Final text response after the tool result is fed
        //      back.
        let scripts = vec![
            finalize_script(finalize_tool_use("tu-1", "ping")),
            finalize_script(finalize_text("done")),
        ];

        let ping: ErasedToolDefinition = PingTool.into();
        let store = MemoryStore::default();
        let mut agent = build_agent_on(Arc::new(store.clone()), scripts, vec![ping]);
        // Mirror what `SessionContextWrapper::spawn_agent` does in
        // production: tagging the agent with its sub-agent id keeps
        // bus events aligned to the [`ThreadKind::Sub`]
        // entries the journal would write.
        start_sub_agent(&mut agent, 1).await;

        let (_handle, recorded) = observe_with(&agent, &store);

        agent
            .run_single_turn("run ping".to_string())
            .await
            .expect("run_single_turn");

        let events = recorded.lock().unwrap().clone();
        let expected = vec![
            EventLabel::AgentStart(AgentId::Sub(1)),
            // The sub-agent's user prompt is stored before the
            // first round.
            EventLabel::Stored {
                agent_id: AgentId::Sub(1),
                kind: "User",
            },
            // First inference: MessageStart opens the assistant
            // slot, the streaming protocol's Start event flows
            // through MessageUpdate (script step 0 emits Start
            // + Done), then the finalized tool-use message is
            // stored.
            EventLabel::MessageStart(AgentId::Sub(1)),
            EventLabel::MessageStream {
                agent_id: AgentId::Sub(1),
                event_kind: "start",
            },
            EventLabel::MessageStream {
                agent_id: AgentId::Sub(1),
                event_kind: "done",
            },
            EventLabel::Stored {
                agent_id: AgentId::Sub(1),
                kind: "Assistant",
            },
            EventLabel::ToolExecutionStart {
                agent_id: AgentId::Sub(1),
                call_id: "tu-1".to_string(),
                tool: "ping".to_string(),
            },
            // After each tool call: the stored ToolResult
            // wire-message, which carries the result, then
            // ToolExecutionEnd, which says the call ended.
            EventLabel::Stored {
                agent_id: AgentId::Sub(1),
                kind: "ToolResult",
            },
            EventLabel::ToolExecutionEnd {
                agent_id: AgentId::Sub(1),
                call_id: "tu-1".to_string(),
                tool: "ping".to_string(),
                is_error: false,
            },
            // Second inference: same start, stream and stored
            // response as the first; the model returned plain text this time.
            EventLabel::MessageStart(AgentId::Sub(1)),
            EventLabel::MessageStream {
                agent_id: AgentId::Sub(1),
                event_kind: "start",
            },
            EventLabel::MessageStream {
                agent_id: AgentId::Sub(1),
                event_kind: "done",
            },
            EventLabel::Stored {
                agent_id: AgentId::Sub(1),
                kind: "Assistant",
            },
            EventLabel::SubAgentEnd {
                parent: AgentId::Main,
                child: AgentId::Sub(1),
            },
            EventLabel::AgentEnd(AgentId::Sub(1)),
        ];
        assert_eq!(events, expected, "unexpected event sequence: {events:#?}");
        assert_eq!(
            tool_results(&agent),
            [("ping".to_string(), "pong".to_string(), false)],
            "the stored result carries the tool's payload"
        );
    }

    /// Summary, body and error flag of every tool result in `agent`'s
    /// transcript, which holds what the agent stored.
    fn tool_results(agent: &Agent) -> Vec<(String, String, bool)> {
        let results = agent.messages().into_iter().filter_map(|message| {
            let Some(Message::ToolResult(result)) = message.as_stored_wire() else {
                return None;
            };
            let details = result.details.clone().expect("a result has details");
            let details: ToolDetails = serde_json::from_value(details).expect("tool details");
            let ToolDetails::Text { summary, body } = details else {
                panic!("a text result: {details:?}");
            };
            Some((summary, body, result.is_error))
        });
        results.collect()
    }

    #[tokio::test]
    async fn a_turn_ends_after_the_messages_of_its_rounds_are_stored() {
        // A tool-use round followed by a text round. The tool round
        // stores its response and its one tool result, the text round its
        // response. `AgentEnd` follows, with the whole turn in the
        // transcript.
        let scripts = vec![
            finalize_script(finalize_tool_use("tu-1", "ping")),
            finalize_script(finalize_text("done")),
        ];
        let store = MemoryStore::default();
        let mut agent = build_agent_on(Arc::new(store.clone()), scripts, vec![PingTool.into()]);
        agent.set_agent_id(AgentId::Main);

        let timeline: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let stored = Arc::clone(&timeline);
        store.watch(move |item| {
            let Stored::Message { message, .. } = item else {
                return;
            };
            let what = match message.as_stored_wire() {
                Some(Message::User(_)) => "user".to_string(),
                Some(Message::Assistant(assistant)) => {
                    let calls = assistant.content.iter();
                    let calls = calls.filter(|c| matches!(c, AssistantContent::ToolCall(_)));
                    let texts = assistant.content.iter();
                    let texts = texts.filter(|c| matches!(c, AssistantContent::Text(_)));
                    format!("assistant calls={} texts={}", calls.count(), texts.count())
                }
                Some(Message::ToolResult(result)) => format!("result of {}", result.tool_name),
                None => "other".to_string(),
            };
            stored.lock().unwrap().push(what);
        });
        let announced = Arc::clone(&timeline);
        let _handle = agent.subscribe(listener_from_sync(move |event| match event {
            AgentEvent::AgentEnd { .. } => announced.lock().unwrap().push("agent end".into()),
            _ => {}
        }));

        agent
            .run_single_turn("run ping".to_string())
            .await
            .expect("run");

        assert_eq!(
            *timeline.lock().unwrap(),
            [
                "user",
                // First round: the tool-use response and the ping result.
                "assistant calls=1 texts=0",
                "result of ping",
                // Second round: the text reply, no tools.
                "assistant calls=0 texts=1",
                "agent end",
            ]
        );
        assert_eq!(
            agent.messages().len(),
            4,
            "transcript: user + assistant + tool_result + assistant"
        );
    }

    #[tokio::test]
    async fn foreground_tool_progress_emits_update_before_end() {
        // A tool that calls `emit_update` during execution must surface
        // a `ToolExecutionUpdate` on the bus, ordered strictly between
        // the call's `ToolExecutionStart` and `ToolExecutionEnd`. The
        // inline-await contract is what guarantees the update cannot
        // overtake the end event.
        let scripts = vec![
            finalize_script(finalize_tool_use("tu-1", "progress")),
            finalize_script(finalize_text("done")),
        ];
        let mut agent = build_agent(scripts, vec![ProgressTool.into()]);
        agent.set_agent_id(AgentId::Main);

        let captured: Arc<Mutex<Vec<AgentEvent>>> = Arc::new(Mutex::new(Vec::new()));
        let captured_clone = Arc::clone(&captured);
        let _handle = agent.subscribe(listener_from_sync(move |event| {
            if matches!(
                event,
                AgentEvent::ToolExecutionStart { .. }
                    | AgentEvent::ToolExecutionUpdate { .. }
                    | AgentEvent::ToolExecutionEnd { .. }
            ) {
                captured_clone.lock().unwrap().push(event.clone());
            }
        }));

        agent
            .run_single_turn("run progress".to_string())
            .await
            .expect("run_single_turn");

        let events = captured.lock().unwrap().clone();
        assert_eq!(
            events.len(),
            3,
            "expected Start, Update, End for the one tool call: {events:#?}"
        );

        assert!(
            matches!(
                &events[0],
                AgentEvent::ToolExecutionStart { call_id, tool, .. }
                    if call_id == "tu-1" && tool == "progress"
            ),
            "first event must be ToolExecutionStart: {:#?}",
            events[0]
        );

        match &events[1] {
            AgentEvent::ToolExecutionUpdate {
                agent_id,
                call_id,
                tool,
                partial,
                ..
            } => {
                assert_eq!(*agent_id, AgentId::Main);
                assert_eq!(call_id, "tu-1");
                // The update inherits the originating call's tool name so
                // it carries the same correlation fields as the bracket.
                assert_eq!(tool, "progress");
                assert!(
                    matches!(partial, ToolDetails::Text { body, .. } if body == "halfway"),
                    "partial must be the snapshot the tool emitted: {partial:#?}"
                );
            }
            other => panic!("second event must be ToolExecutionUpdate, got {other:#?}"),
        }

        assert!(
            matches!(
                &events[2],
                AgentEvent::ToolExecutionEnd { call_id, tool, .. }
                    if call_id == "tu-1" && tool == "progress"
            ),
            "third event must be ToolExecutionEnd: {:#?}",
            events[2]
        );
    }

    #[tokio::test]
    async fn tool_result_persistence_event_carries_structured_details_by_id() {
        // Every tool call stores a `ToolResult` message whose
        // `details` field carries the structured [`ToolDetails`]
        // payload serialized to `Value`, so the
        // on-disk record can pin both the LLM-facing content (used
        // by the next inference) and the renderer payload (used by
        // resumed sessions to rehydrate diffs /
        // bash exit codes / sub-agent reports without re-running
        // the tool).
        use crate::message::AgentMessageKind;
        let scripts = vec![
            finalize_script(finalize_tool_use("tu-only", "ping")),
            finalize_script(finalize_text("done")),
        ];
        let ping: ErasedToolDefinition = PingTool.into();
        let store = MemoryStore::default();
        let mut agent = build_agent_on(Arc::new(store.clone()), scripts, vec![ping]);
        start_sub_agent(&mut agent, 42).await;

        agent
            .run_single_turn("run ping".to_string())
            .await
            .expect("run_single_turn");

        // Every stored `ToolResult`, so the test can assert on the rich
        // payload.
        let mut results = stored_messages(&store);
        results.retain(|message| {
            matches!(
                &message.kind,
                AgentMessageKind::Wire(Message::ToolResult(_))
            )
        });
        assert_eq!(
            results.len(),
            1,
            "expected exactly one stored ToolResult: {results:#?}"
        );
        let AgentMessageKind::Wire(Message::ToolResult(tr)) = &results[0].kind else {
            unreachable!("only tool results were kept");
        };

        assert_eq!(tr.tool_call_id, "tu-only");
        assert_eq!(tr.tool_name, "ping");
        assert!(!tr.is_error);

        // The details field carries the structured `ToolDetails`
        // serialized to JSON; deserializing it back gets us the
        // original payload the tool returned.
        let details_value = tr
            .details
            .as_ref()
            .expect("details Value present on ToolResult");
        let payload: ToolDetails = serde_json::from_value(details_value.clone())
            .expect("details deserialize back to ToolDetails");
        match payload {
            ToolDetails::Text { summary, body } => {
                assert_eq!(summary, "ping");
                assert_eq!(body, "pong");
            }
            other => panic!("expected ToolDetails::Text, got {other:#?}"),
        }
    }

    #[tokio::test]
    async fn goal_tool_capability_is_main_only_and_opt_in() {
        let mut tool: ErasedToolDefinition = PingTool.into();
        tool.func = Arc::new(|ctx, _| {
            Box::pin(async move {
                let result = ctx.goal(crate::goal::GoalAction::Get).await;
                Ok(ToolOutcome {
                    structured_content: None,
                    content: Vec::new(),
                    details: ToolDetails::Text {
                        summary: String::new(),
                        body: String::new(),
                    },
                    is_error: result.is_err(),
                })
            })
        });
        let mut agent = build_agent(Vec::new(), vec![tool]);
        assert!(
            agent
                .execute_tool("call", "ping", serde_json::json!({}))
                .await
                .unwrap()
                .is_error
        );
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed = Arc::clone(&calls);
        agent.set_goal_control(
            Arc::new(move |_, _, _| {
                observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Box::pin(async { Ok(None) })
            }),
            Arc::new(|_| Box::pin(async { Ok(0) })),
        );
        assert!(
            !agent
                .execute_tool("call", "ping", serde_json::json!({}))
                .await
                .unwrap()
                .is_error
        );
        agent.set_agent_id(AgentId::Sub(1));
        assert!(
            agent
                .execute_tool("call", "ping", serde_json::json!({}))
                .await
                .unwrap()
                .is_error
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn wait_capability_requires_host_opt_in_and_main() {
        let mut tool: ErasedToolDefinition = PingTool.into();
        tool.func = Arc::new(|ctx, _| {
            Box::pin(async move {
                ctx.request_wait()?;
                Ok(ToolOutcome {
                    structured_content: None,
                    content: Vec::new(),
                    details: ToolDetails::Text {
                        summary: "Wait".into(),
                        body: String::new(),
                    },
                    is_error: false,
                })
            })
        });
        let mut agent = build_agent(Vec::new(), vec![tool]);
        assert!(
            agent
                .execute_tool("wait", "ping", serde_json::json!({}))
                .await
                .is_err()
        );
        agent.enable_wait();
        assert!(
            agent
                .execute_tool("wait", "ping", serde_json::json!({}))
                .await
                .is_ok()
        );
        agent.set_agent_id(AgentId::Sub(1));
        assert!(
            agent
                .execute_tool("wait", "ping", serde_json::json!({}))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn host_context_is_persistable_but_does_not_wake_a_turn() {
        use crate::message::AgentMessageKind;
        let waiting = MemoryStore::default();
        let mut agent = build_agent_on(
            Arc::new(waiting.clone()),
            vec![
                finalize_script(finalize_text("ok")),
                finalize_script(finalize_text("ok")),
            ],
            Vec::new(),
        );
        agent.context.set(Some("snapshot".into()));
        assert!(matches!(
            agent.wake(CancellationToken::new()).await.unwrap(),
            crate::WakeOutcome::Empty
        ));
        agent
            .prompt("real user".into(), CancellationToken::new())
            .await
            .unwrap();
        {
            let messages = stored_messages(&waiting);
            assert!(matches!(
                messages[0].kind,
                AgentMessageKind::InternalContext(_)
            ));
            assert!(matches!(
                messages[1].kind,
                AgentMessageKind::Wire(Message::User(_))
            ));
        }
        agent.context.set(Some("stale goal".into()));
        agent.context.set(Some("revised goal".into()));
        waiting.follow_up(AgentId::Main, "new user request");
        agent
            .prompt_context("continue goal".into(), None, CancellationToken::new())
            .await
            .unwrap();
        let messages = stored_messages(&waiting);
        assert!(matches!(
            &messages[3].kind,
            AgentMessageKind::InternalContext(context) if context.text == "continue goal"
        ));
        assert!(matches!(&messages[4].kind,
            AgentMessageKind::InternalContext(context) if context.text == "revised goal"));
        assert!(matches!(
            &messages[5].kind,
            AgentMessageKind::Wire(Message::User(_))
        ));
    }

    #[tokio::test]
    async fn run_single_turn_brackets_with_agent_lifecycle() {
        // Drives `run_single_turn` (the public sub-agent entry
        // point) and verifies the bus brackets every turn with an
        // `AgentStart` / `AgentEnd` pair tagged with the agent's
        // id.
        for stop_reason in [StopReason::Stop, StopReason::Length, StopReason::ToolUse] {
            let mut final_response = finalize_text("ok");
            final_response.stop_reason = stop_reason;
            let scripts = vec![
                finalize_script(final_response),
                finalize_script(finalize_text("later answer")),
            ];

            let store = MemoryStore::default();
            let mut agent = build_agent_on(Arc::new(store.clone()), scripts, Vec::new());
            start_sub_agent(&mut agent, 7).await;

            let (_handle, recorded) = observe_with(&agent, &store);

            agent
                .run_single_turn("test prompt".to_string())
                .await
                .expect("run_single_turn");

            let events = recorded.lock().unwrap().clone();
            assert_eq!(
                events,
                vec![
                    EventLabel::AgentStart(AgentId::Sub(7)),
                    EventLabel::Stored {
                        agent_id: AgentId::Sub(7),
                        kind: "User",
                    },
                    EventLabel::MessageStart(AgentId::Sub(7)),
                    EventLabel::MessageStream {
                        agent_id: AgentId::Sub(7),
                        event_kind: "start",
                    },
                    EventLabel::MessageStream {
                        agent_id: AgentId::Sub(7),
                        event_kind: "done",
                    },
                    EventLabel::Stored {
                        agent_id: AgentId::Sub(7),
                        kind: "Assistant",
                    },
                    EventLabel::SubAgentEnd {
                        parent: AgentId::Main,
                        child: AgentId::Sub(7)
                    },
                    EventLabel::AgentEnd(AgentId::Sub(7)),
                ],
                "unexpected event sequence: {events:#?}"
            );
            let later = agent
                .run_single_turn("a later side question".into())
                .await
                .unwrap();
            assert_eq!(
                later.text, "later answer",
                "a later turn cannot reuse the initial run's outcome"
            );
            assert_eq!(
                store
                    .stored()
                    .iter()
                    .filter(|item| matches!(item, Stored::SubAgentEnd { .. }))
                    .count(),
                1
            );
        }
    }

    #[tokio::test]
    async fn prompt_stores_the_user_message_before_the_first_round() {
        // The top-level entry point stores the user prompt and
        // appends it to the transcript before the round loop
        // begins. This is what writes the user's typed input to
        // disk.
        let scripts = vec![finalize_script(finalize_text("done"))];

        let store = MemoryStore::default();
        let mut agent = build_agent_on(Arc::new(store.clone()), scripts, Vec::new());

        let (_handle, recorded) = observe_with(&agent, &store);

        agent
            .prompt("hello agent".to_string(), CancellationToken::new())
            .await
            .expect("prompt");

        let events = recorded.lock().unwrap().clone();
        assert_eq!(
            events,
            vec![
                EventLabel::AgentStart(AgentId::Main),
                EventLabel::Stored {
                    agent_id: AgentId::Main,
                    kind: "User",
                },
                EventLabel::MessageStart(AgentId::Main),
                EventLabel::MessageStream {
                    agent_id: AgentId::Main,
                    event_kind: "start",
                },
                EventLabel::MessageStream {
                    agent_id: AgentId::Main,
                    event_kind: "done",
                },
                EventLabel::Stored {
                    agent_id: AgentId::Main,
                    kind: "Assistant",
                },
                EventLabel::AgentEnd(AgentId::Main),
            ],
            "unexpected event sequence: {events:#?}"
        );

        // The transcript reflects both the user prompt and the
        // assistant reply.
        assert_eq!(agent.messages().len(), 2);
    }

    #[tokio::test]
    async fn prompt_on_unseeded_agent_runs_with_empty_system_prompt() {
        // The assembled system prompt defaults to the empty string, so
        // a host that drives a turn before calling `seed_session`
        // degrades to a promptless turn instead of panicking. Every
        // provider tolerates an empty system prompt (it sends none), so
        // this is a clean fallback, not a misuse trap.
        let provider: Arc<dyn Provider> = Arc::new(
            ScriptedProvider::new(vec![ProviderScript::from_events(finalize_script(
                finalize_text("ok"),
            ))])
            .on_exhausted(ExhaustedBehavior::Panic),
        );
        let store = MemoryStore::default();
        let mut agent = Agent::with_provider(
            std::env::temp_dir(),
            Vec::new(),
            Vec::new(),
            provider,
            Arc::new(scripted_model_info()),
            StreamOptions::default(),
            None,
            Arc::new(store.clone()),
            TaskRegistry::new(Arc::new(store)),
        );
        // Deliberately not seeded.
        assert_eq!(agent.assembled_system_prompt(), "");

        agent
            .prompt("hello".to_string(), CancellationToken::new())
            .await
            .expect("an unseeded agent should run a turn, not panic");
    }

    #[tokio::test]
    async fn continue_run_drives_existing_transcript_without_appending() {
        // `continue_turn` is the recovery / continuation entry point:
        // the binary uses it after a recoverable error to retry
        // inference against the user message that's already on the
        // transcript, without storing the user prompt again (the
        // prior `prompt` call already wrote it). Here we seed a
        // transcript ending in a user-role message and verify
        // `continue_turn` drives one turn without storing any extra
        // User message.
        let scripts = vec![finalize_script(finalize_text("retried"))];

        // Seed a user-role last message — typically the prompt the
        // user already submitted before the previous turn errored
        // out.
        let store = MemoryStore::default();
        let mut agent = build_agent_from(
            Arc::new(store.clone()),
            TaskRegistry::default(),
            scripts
                .into_iter()
                .map(ProviderScript::from_events)
                .collect(),
            Vec::new(),
            vec![AgentMessage::wire(Message::User(UserMessage::text(
                "retry me",
            )))],
        );

        let (_handle, recorded) = observe_with(&agent, &store);

        agent
            .continue_turn(CancellationToken::new())
            .await
            .expect("continue_turn");

        let events = recorded.lock().unwrap().clone();
        assert_eq!(
            events,
            vec![
                EventLabel::AgentStart(AgentId::Main),
                // No stored User message here — that's the
                // distinguishing feature of `continue_turn` vs
                // `prompt`.
                EventLabel::MessageStart(AgentId::Main),
                EventLabel::MessageStream {
                    agent_id: AgentId::Main,
                    event_kind: "start",
                },
                EventLabel::MessageStream {
                    agent_id: AgentId::Main,
                    event_kind: "done",
                },
                EventLabel::Stored {
                    agent_id: AgentId::Main,
                    kind: "Assistant",
                },
                EventLabel::AgentEnd(AgentId::Main),
            ],
            "unexpected event sequence: {events:#?}"
        );

        // The seeded user prompt + the assistant reply are both
        // visible in the transcript.
        assert_eq!(agent.messages().len(), 2);
    }

    #[tokio::test]
    async fn continue_run_rejects_assistant_role_last_message() {
        // The wire layer requires the transcript to end in a
        // user-role (or tool-result) message before inference.
        // `continue_turn` enforces that precondition with a fatal
        // error rather than letting the model API surface an
        // obscure 4xx.
        // Seed an assistant-role last message.
        let mut agent = build_agent_with_transcript(
            Vec::new(),
            Vec::new(),
            vec![AgentMessage::wire(Message::Assistant(AssistantMessage {
                content: vec![AssistantContent::Text(TextContent {
                    text: "hi".into(),
                    text_signature: None,
                })],
                ..AssistantMessage::empty()
            }))],
        );

        let err = agent
            .continue_turn(CancellationToken::new())
            .await
            .expect_err("continue_turn must reject assistant-role last message");
        assert!(
            matches!(err, crate::TurnError::Fatal(_)),
            "expected Fatal error, got: {err:?}"
        );
    }

    #[tokio::test]
    async fn continue_run_rejects_empty_transcript() {
        // Empty transcript is the other shape that's invalid: the
        // model needs *something* user-side to respond to. Same
        // fatal-error contract as the assistant-last case.
        let mut agent = build_agent(Vec::new(), Vec::new());

        let err = agent
            .continue_turn(CancellationToken::new())
            .await
            .expect_err("continue_turn must reject empty transcript");
        assert!(
            matches!(err, crate::TurnError::Fatal(_)),
            "expected Fatal error, got: {err:?}"
        );
    }

    #[tokio::test]
    async fn continue_run_accepts_task_notification_last_message() {
        // A task notification has no stored wire message but projects to
        // a user-role message, so a notification-tailed transcript is a valid
        // provider request. This is the wake+overflow recovery shape: a
        // task finishes while idle, its notification is drained as the tail,
        // inference overflows, and compaction reseeds a transcript ending
        // in the notification. `continue_turn` must accept it rather than
        // fatal-error on the missing stored wire message.
        let scripts = vec![finalize_script(finalize_text("woke up"))];
        let mut agent = build_agent_with_transcript(
            scripts,
            Vec::new(),
            vec![AgentMessage::task_notification(TaskNotification::new(
                "sleep 1".into(),
                TaskNotificationKind::Bash,
                TaskOutcome::Succeeded,
                "Background task #1 finished: sleep 1 — done".into(),
            ))],
        );

        agent
            .continue_turn(CancellationToken::new())
            .await
            .expect("continue_turn must accept a task-notification tail");
    }

    #[tokio::test]
    async fn prompt_returns_aborted_on_provider_side_cancel() {
        // The provider emits an `Error { reason: Aborted, ... }`
        // terminal (mirroring what the real providers do when their
        // own `select_cancel` arm fires). The agent should observe
        // the `ErrorCategory::Aborted` and return `TurnError::Aborted`
        // rather than the generic `TurnError::Recoverable` it uses
        // for other errors.
        //
        // This is the "provider won the cancel race" half of the
        // contract; the agent-side `select!` on cancel is covered
        // separately.
        let scripts = vec![aborted_script(finalize_text(""))];

        let mut agent = build_agent(scripts, Vec::new());
        let err = agent
            .prompt("hello".to_string(), CancellationToken::new())
            .await
            .expect_err("aborted-flavoured terminal should bubble up");
        assert!(
            matches!(err, crate::TurnError::Aborted),
            "expected TurnError::Aborted, got: {err:?}"
        );

        // Transcript invariant: the aborted assistant message is
        // pushed so resume sees the same shape the live session
        // did, even though `transform_messages` rule 5 drops it
        // before the next inference.
        let messages = agent.messages();
        assert!(matches!(
            messages.last().and_then(|m| m.as_stored_wire()),
            Some(Message::Assistant(a)) if a.stop_reason == StopReason::Aborted
        ));
    }

    #[tokio::test]
    async fn prompt_returns_aborted_when_token_fired_before_call() {
        // Pre-cancelling the token before calling `prompt` should
        // short-circuit through the pre-iteration check in
        // `execute_turn` — no inference runs, no events emitted past
        // the lifecycle bracket, the call returns `Aborted`.
        //
        // We script one inference defensively; if the agent ever
        // actually polls the provider (regression: forgot to honour
        // the pre-iteration cancel check), the scripted provider's
        // strict mode would still let the test pass since the
        // script exists — so we additionally assert the recorded
        // event sequence never enters the `MessageStart Assistant`
        // phase.
        let scripts = vec![finalize_script(finalize_text("should not run"))];
        let store = MemoryStore::default();
        let mut agent = build_agent_on(Arc::new(store.clone()), scripts, Vec::new());

        let (_handle, recorded) = observe_with(&agent, &store);

        let token = CancellationToken::new();
        token.cancel();

        let err = agent
            .prompt("hello".to_string(), token)
            .await
            .expect_err("pre-cancelled token must abort the turn");
        assert!(
            matches!(err, crate::TurnError::Aborted),
            "expected TurnError::Aborted, got: {err:?}"
        );

        let events = recorded.lock().unwrap().clone();
        let saw_assistant_start = events
            .iter()
            .any(|ev| matches!(ev, EventLabel::MessageStart(_)));
        assert!(
            !saw_assistant_start,
            "pre-cancelled prompt must not open an assistant slot, got: {events:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn cancel_mid_stream_pushes_aborted_partial_and_allows_followup() {
        // End-to-end smoke test for the cancellation invariant:
        // firing the token mid-stream should leave the transcript in
        // a shape that lets a second `prompt` call succeed without
        // any manual repair. We use a scripted provider whose first
        // step is an immediate `Start` and whose second step is gated
        // by a long delay, and a canceller task on a much shorter
        // timer. Under `start_paused` tokio advances the virtual clock
        // to the nearest deadline only once every task is parked, so
        // the 50ms cancel deterministically fires before the 60s Done
        // (no wall-clock race). The follow-up turn uses a normal
        // scripted Done so we can verify the agent is still healthy.
        use aj_models::scripted::ProviderScript;

        let mut partial = AssistantMessage::empty();
        partial.api = SCRIPT_API.to_string();
        partial.provider = SCRIPT_PROVIDER.to_string();
        partial.model = SCRIPT_MODEL.to_string();

        let mut final_msg = partial.clone();
        final_msg.stop_reason = StopReason::Stop;

        let slow_script = ProviderScript::new()
            .push_immediate(AssistantMessageEvent::Start {
                partial: partial.clone(),
            })
            // Far past the cancel's 50ms timer, so under paused time
            // the cancel always fires first and this step never lands.
            .push(
                std::time::Duration::from_secs(60),
                AssistantMessageEvent::Done {
                    reason: DoneReason::Stop,
                    message: final_msg,
                },
            );
        let followup_script =
            ProviderScript::from_events(finalize_script(finalize_text("followup ok")));

        let provider: Arc<dyn Provider> = Arc::new(
            ScriptedProvider::new(vec![slow_script, followup_script])
                .on_exhausted(ExhaustedBehavior::Panic),
        );
        let model_info = Arc::new(scripted_model_info());
        let store = MemoryStore::default();
        let mut agent = Agent::with_provider(
            std::env::temp_dir(),
            Vec::new(),
            Vec::new(),
            provider,
            model_info,
            StreamOptions::default(),
            None,
            Arc::new(store.clone()),
            TaskRegistry::new(Arc::new(store)),
        );
        agent.seed_session(AgentSeed {
            assembled_system_prompt: Some("test system prompt".to_string()),
            ..AgentSeed::default()
        });

        let cancel = CancellationToken::new();
        let cancel_for_fire = cancel.clone();
        let fire_handle = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            cancel_for_fire.cancel();
        });

        let err = agent
            .prompt("first".to_string(), cancel)
            .await
            .expect_err("mid-stream cancel should abort the turn");
        fire_handle.await.expect("cancel firer joined");
        assert!(
            matches!(err, crate::TurnError::Aborted),
            "expected TurnError::Aborted, got: {err:?}"
        );

        // Transcript invariant: ends in an `Aborted`-flavoured
        // assistant message paired with the user prompt. No
        // dangling tool calls (the partial had none).
        let messages = agent.messages();
        let kinds: Vec<&'static str> = messages.iter().map(agent_message_kind_label).collect();
        assert_eq!(
            kinds,
            vec!["User", "Assistant"],
            "transcript should be [user, aborted-assistant] after cancel"
        );
        let last_assistant = match messages.last().and_then(|m| m.as_stored_wire()) {
            Some(Message::Assistant(a)) => a,
            _ => panic!("expected trailing assistant message"),
        };
        assert_eq!(last_assistant.stop_reason, StopReason::Aborted);

        // Follow-up prompt with a fresh (un-fired) cancel token
        // succeeds — proves the aborted message didn't poison the
        // agent's state. `transform_messages` rule 5 drops the
        // aborted assistant before the next inference, so the
        // scripted provider sees only the new user message and
        // responds normally.
        agent
            .prompt("second".to_string(), CancellationToken::new())
            .await
            .expect("follow-up prompt should succeed");
    }

    #[tokio::test(start_paused = true)]
    async fn a_cancelled_turn_preserves_the_partial_the_provider_priced() {
        // The scripted adapter seals the immediate Start partial from the
        // model's snapshotted rates. The delayed terminal never lands before
        // cancellation, so the agent must preserve that priced snapshot
        // without reproducing the adapter's arithmetic.
        use aj_models::scripted::ProviderScript;

        let mut partial = AssistantMessage::empty();
        partial.api = SCRIPT_API.to_string();
        partial.provider = SCRIPT_PROVIDER.to_string();
        partial.model = SCRIPT_MODEL.to_string();
        // The counts an opening frame reports: the request was billed
        // for these before a single output token existed.
        partial.usage.input = 1_000;
        partial.usage.cache_read = 2_000;
        partial.usage.cache_write = 500;

        let mut final_msg = partial.clone();
        final_msg.stop_reason = StopReason::Stop;

        let slow_script = ProviderScript::new()
            .push_immediate(AssistantMessageEvent::Start {
                partial: partial.clone(),
            })
            .push(
                std::time::Duration::from_secs(60),
                AssistantMessageEvent::Done {
                    reason: DoneReason::Stop,
                    message: final_msg,
                },
            );

        let provider: Arc<dyn Provider> = Arc::new(
            ScriptedProvider::new(vec![slow_script]).on_exhausted(ExhaustedBehavior::Panic),
        );
        let model_info = Arc::new(ModelInfo {
            cost: ModelCost {
                input: 3.0,
                output: 15.0,
                cache_read: 0.3,
                cache_write: 3.75,
                tiers: Vec::new(),
            },
            ..scripted_model_info()
        });
        let store = MemoryStore::default();
        let mut agent = Agent::with_provider(
            std::env::temp_dir(),
            Vec::new(),
            Vec::new(),
            provider,
            model_info,
            StreamOptions::default(),
            None,
            Arc::new(store.clone()),
            TaskRegistry::new(Arc::new(store)),
        );
        agent.seed_session(AgentSeed {
            assembled_system_prompt: Some("test system prompt".to_string()),
            ..AgentSeed::default()
        });

        let cancel = CancellationToken::new();
        let cancel_for_fire = cancel.clone();
        let fire_handle = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            cancel_for_fire.cancel();
        });
        let err = agent
            .prompt("first".to_string(), cancel)
            .await
            .expect_err("mid-stream cancel should abort the turn");
        fire_handle.await.expect("cancel firer joined");
        assert!(matches!(err, crate::TurnError::Aborted), "got {err:?}");

        let messages = agent.messages();
        let last_assistant = match messages.last().and_then(|m| m.as_stored_wire()) {
            Some(Message::Assistant(a)) => a,
            _ => panic!("expected trailing assistant message"),
        };
        assert_eq!(last_assistant.stop_reason, StopReason::Aborted);
        assert_eq!(
            last_assistant.usage.input, 1_000,
            "the fixture must reach the synthesis with tokens on the partial, \
             or this test measures nothing"
        );
        assert_eq!(
            last_assistant.usage.total_tokens, 3_500,
            "a cancelled turn totals the tokens the wire reported"
        );
        // 1000 * 3.0/1e6 + 2000 * 0.3/1e6 + 500 * 3.75/1e6
        let expected = 0.003 + 0.000_6 + 0.001_875;
        assert!(
            (last_assistant.usage.cost.total - expected).abs() < 1e-12,
            "a cancelled turn keeps the provider's priced partial: got {} expected {expected}",
            last_assistant.usage.cost.total
        );
    }

    #[tokio::test(start_paused = true)]
    async fn truncated_response_is_retried_then_succeeds() {
        // A provider stream that drops before its terminal frame
        // surfaces as a transient `Error` (via
        // `AssistantMessageEvent::truncated`). The agent's retry layer
        // must re-issue the request rather than accept the truncated response
        // as final. Strict-mode provider: exactly two inferences are
        // scripted (the truncation, then the recovery), so a missing
        // retry would surface `Recoverable` and a spurious extra
        // inference would panic.
        let scripts = vec![
            transient_error_script(),
            finalize_script(finalize_text("recovered")),
        ];
        let store = MemoryStore::default();
        let mut agent = build_agent_on(Arc::new(store.clone()), scripts, Vec::new());

        let (_handle, recorded) = observe_with(&agent, &store);

        let final_text = agent
            .run_single_turn("hello".to_string())
            .await
            .expect("transient truncation should be retried into a successful turn");
        assert_eq!(final_text.text, "recovered");

        // Exactly one StreamRetry was emitted for the truncated attempt.
        let retries: Vec<u32> = recorded
            .lock()
            .unwrap()
            .iter()
            .filter_map(|l| match l {
                EventLabel::StreamRetry(_, attempt) => Some(*attempt),
                _ => None,
            })
            .collect();
        assert_eq!(retries, vec![1], "expected exactly one stream retry");

        let recorded = recorded.lock().unwrap();
        let inferences = recorded
            .iter()
            .filter(|l| matches!(l, EventLabel::MessageStart(_)))
            .count();
        assert_eq!(inferences, 2, "the failed inference is attempted again");
        drop(recorded);

        // Only the recovered response — not the truncated one — landed on
        // the transcript.
        let messages = agent.messages();
        let last_assistant = match messages.last().and_then(|m| m.as_stored_wire()) {
            Some(Message::Assistant(a)) => a,
            _ => panic!("expected trailing assistant message"),
        };
        assert_eq!(last_assistant.stop_reason, StopReason::Stop);
    }

    /// `last_assistant` exposes the terminal success message right after
    /// a turn so the host's post-turn policy can classify it.
    #[tokio::test]
    async fn last_assistant_reflects_terminal_message() {
        let scripts = vec![finalize_script(finalize_text("hello world"))];
        let mut agent = build_agent(scripts, Vec::new());

        let text = agent
            .run_single_turn("hi".to_string())
            .await
            .expect("scripted success turn");
        assert_eq!(text.text, "hello world");

        let last = agent.last_assistant().expect("terminal message retained");
        assert_eq!(last.stop_reason, StopReason::Stop);
        let body: String = last
            .content
            .iter()
            .filter_map(|c| match c {
                AssistantContent::Text(t) => Some(t.text.as_str()),
                _ => None,
            })
            .collect();
        assert!(body.contains("hello world"));
    }

    /// A token-cap (`Length`) terminal is not a failure: `run_single_turn`
    /// still returns `Ok` with the partial text, but flags the conclusion
    /// `Truncated` so the parent can deliver it while marking it incomplete.
    #[tokio::test]
    async fn run_single_turn_flags_a_length_terminal_as_truncated() {
        let mut msg = finalize_text("partial answer");
        msg.stop_reason = StopReason::Length;
        let scripts = vec![finalize_script(msg)];
        let mut agent = build_agent(scripts, Vec::new());

        let report = agent
            .run_single_turn("go".to_string())
            .await
            .expect("a length terminal still returns Ok with the partial text");
        assert_eq!(report.text, "partial answer");
        assert_eq!(report.conclusion, SubAgentConclusion::Truncated);
    }

    /// `last_assistant` retains a non-retryable error terminal even
    /// though the turn surfaces as an error and the failed message is
    /// not pushed onto the transcript.
    #[tokio::test]
    async fn last_assistant_reflects_error_terminal() {
        let mut agent = build_agent(vec![overflow_error_script()], Vec::new());

        let result = agent.run_single_turn("hi".to_string()).await;
        assert!(result.is_err(), "non-retryable overflow surfaces as error");

        let last = agent.last_assistant().expect("terminal message retained");
        assert_eq!(last.stop_reason, StopReason::Error);
        assert_eq!(
            last.error.as_ref().expect("error retained").category,
            aj_models::types::ErrorCategory::ContextOverflow
        );
    }

    /// A failing sub-agent turn still stores its error terminal, carrying
    /// `stop_reason == Error`, even though that message is kept out of the
    /// in-memory transcript. A client shows a run without an end record as
    /// failed from this terminal. If this stopped holding, it would show a
    /// failed sub-agent as completed.
    #[tokio::test]
    async fn a_failed_turn_stores_an_error_stop_reason_terminal() {
        let store = MemoryStore::default();
        let mut agent = build_agent_on(
            Arc::new(store.clone()),
            vec![overflow_error_script()],
            Vec::new(),
        );

        let result = agent.run_single_turn("hi".to_string()).await;
        assert!(result.is_err(), "non-retryable overflow surfaces as error");

        let stop_reasons: Vec<StopReason> = stored_messages(&store)
            .iter()
            .filter_map(|message| match message.as_stored_wire() {
                Some(Message::Assistant(a)) => Some(a.stop_reason.clone()),
                _ => None,
            })
            .collect();
        assert!(
            stop_reasons.contains(&StopReason::Error),
            "the error terminal must be stored so a client can show the run as failed"
        );
    }

    /// `delivered_report` annotates only a `Truncated` report (so the model
    /// treats it as incomplete) and passes everything else through verbatim.
    #[test]
    fn delivered_report_annotates_only_truncated() {
        let truncated = crate::delivered_report(SubAgentConclusion::Truncated, "partial");
        assert!(truncated.starts_with("partial"));
        assert!(truncated.contains(crate::SUBAGENT_TRUNCATION_NOTE));

        assert_eq!(
            crate::delivered_report(SubAgentConclusion::Completed, "done"),
            "done"
        );
        assert_eq!(
            crate::delivered_report(SubAgentConclusion::Failed, "boom"),
            "boom"
        );
    }

    #[test]
    fn scan_dangling_tool_uses_finds_unmatched_ids() {
        // Sanity check on the test-only helper: a transcript
        // ending in an assistant tool_call without a matching
        // tool_result reports the dangling id.
        use aj_models::types::ToolResultMessage;

        let transcript = vec![
            AgentMessage::wire(Message::User(UserMessage::text("hi"))),
            AgentMessage::wire(Message::Assistant(AssistantMessage {
                content: vec![AssistantContent::ToolCall(ToolCall {
                    is_raw: false,
                    id: "tu-1".to_string(),
                    name: "ping".to_string(),
                    arguments: serde_json::json!({}),
                })],
                ..AssistantMessage::empty()
            })),
        ];
        let dangling = super::scan_dangling_tool_uses(&transcript);
        assert!(dangling.contains("tu-1"));

        let mut transcript_with_resolution = transcript.clone();
        transcript_with_resolution.push(AgentMessage::wire(Message::ToolResult(
            ToolResultMessage::text("tu-1", "ping", "done", false),
        )));
        assert!(super::scan_dangling_tool_uses(&transcript_with_resolution).is_empty());
    }

    #[tokio::test]
    async fn before_tool_call_hook_can_mutate_tool_input() {
        // The hook flips the tool's input from `{}` to `{"flag": true}`;
        // a tool that records its input in its outcome body proves the
        // mutated args reached `execute`.
        use std::sync::Arc;

        use crate::hooks::{BeforeToolCallHook, BeforeToolCallOutcome, ToolCallContext};

        #[derive(Clone)]
        struct EchoTool;

        #[derive(serde::Deserialize, schemars::JsonSchema)]
        struct EchoInput {
            #[serde(default)]
            flag: bool,
        }

        impl ToolDefinition for EchoTool {
            type Input = EchoInput;
            fn name(&self) -> &'static str {
                "echo"
            }
            fn description(&self) -> &'static str {
                "Test tool that echoes its flag input"
            }
            async fn execute(
                &self,
                _ctx: &mut dyn ToolContext,
                input: EchoInput,
            ) -> Result<ToolOutcome, crate::BoxError> {
                Ok(ToolOutcome {
                    structured_content: None,
                    content: vec![aj_models::types::UserContent::text(format!(
                        "flag={}",
                        input.flag
                    ))],
                    details: ToolDetails::Text {
                        summary: "echo".to_string(),
                        body: format!("flag={}", input.flag),
                    },
                    is_error: false,
                })
            }
        }

        let scripts = vec![
            finalize_script(finalize_tool_use("tu-1", "echo")),
            finalize_script(finalize_text("done")),
        ];
        let mut agent = build_agent(scripts, vec![EchoTool.into()]);

        let hook: BeforeToolCallHook = Arc::new(|_ctx: ToolCallContext, _args| {
            Box::pin(async move {
                BeforeToolCallOutcome::Proceed {
                    args: serde_json::json!({ "flag": true }),
                }
            })
        });
        agent.set_before_tool_call(Some(hook));

        agent
            .run_single_turn("run echo".to_string())
            .await
            .expect("run_single_turn");

        // The result says what the tool's execute body was given.
        let results = tool_results(&agent);
        let recorded: Vec<_> = results.iter().map(|(_, body, _)| body.as_str()).collect();
        assert_eq!(
            recorded,
            vec!["flag=true"],
            "before-tool hook should have flipped the flag on the tool's input",
        );
    }

    #[tokio::test]
    async fn before_tool_call_hook_can_short_circuit() {
        // The hook returns `ShortCircuit` so the tool's `execute`
        // never runs; the synthesized outcome flows through the rest
        // of the loop normally.
        use std::sync::Arc;

        use crate::hooks::{BeforeToolCallHook, BeforeToolCallOutcome, ToolCallContext};

        #[derive(Clone)]
        struct ShouldNotRunTool;

        #[derive(serde::Deserialize, schemars::JsonSchema)]
        struct EmptyInput {}

        impl ToolDefinition for ShouldNotRunTool {
            type Input = EmptyInput;
            fn name(&self) -> &'static str {
                "denied"
            }
            fn description(&self) -> &'static str {
                "Tool the before-hook is expected to deny"
            }
            async fn execute(
                &self,
                _ctx: &mut dyn ToolContext,
                _input: EmptyInput,
            ) -> Result<ToolOutcome, crate::BoxError> {
                panic!("execute should not run when the before-hook short-circuits");
            }
        }

        let scripts = vec![
            finalize_script(finalize_tool_use("tu-1", "denied")),
            finalize_script(finalize_text("done")),
        ];
        let mut agent = build_agent(scripts, vec![ShouldNotRunTool.into()]);

        let hook: BeforeToolCallHook = Arc::new(|_ctx: ToolCallContext, _args| {
            Box::pin(async move {
                BeforeToolCallOutcome::ShortCircuit {
                    outcome: ToolOutcome {
                        structured_content: None,
                        content: vec![aj_models::types::UserContent::text("blocked".to_string())],
                        details: ToolDetails::Text {
                            summary: "denied: blocked by policy".to_string(),
                            body: "blocked".to_string(),
                        },
                        is_error: true,
                    },
                }
            })
        });
        agent.set_before_tool_call(Some(hook));

        agent
            .run_single_turn("attempt denied".to_string())
            .await
            .expect("run_single_turn");

        let results = tool_results(&agent).into_iter();
        let recorded: Vec<_> = results
            .map(|(summary, _, error)| (summary, error))
            .collect();
        assert_eq!(
            recorded,
            vec![("denied: blocked by policy".to_string(), true)]
        );
    }

    #[tokio::test]
    async fn after_tool_call_hook_can_rewrite_outcome() {
        // The hook flips `is_error` from `false` to `true` and
        // rewrites the body — the ping tool would have returned a
        // success outcome, but the after-hook overrides it.
        use std::sync::Arc;

        use crate::hooks::{AfterToolCallHook, ToolCallContext};

        let scripts = vec![
            finalize_script(finalize_tool_use("tu-1", "ping")),
            finalize_script(finalize_text("done")),
        ];
        let mut agent = build_agent(scripts, vec![PingTool.into()]);

        let hook: AfterToolCallHook = Arc::new(|_ctx: ToolCallContext, outcome| {
            Box::pin(async move {
                outcome.is_error = true;
                if let ToolDetails::Text { body, .. } = &mut outcome.details {
                    *body = "[redacted]".to_string();
                }
            })
        });
        agent.set_after_tool_call(Some(hook));

        agent
            .run_single_turn("run ping".to_string())
            .await
            .expect("run_single_turn");

        let results = tool_results(&agent).into_iter();
        let recorded: Vec<_> = results.map(|(_, body, error)| (body, error)).collect();
        assert_eq!(recorded, vec![("[redacted]".to_string(), true)]);
    }

    #[tokio::test]
    async fn should_stop_after_round_hook_ends_turn_before_next_inference() {
        // The hook returns `true` so the agent breaks out of the
        // round loop after the first tool batch — no second
        // inference is run, and the strict-mode scripted provider
        // would panic if a second inference were attempted.
        use std::sync::Arc;

        use crate::hooks::ShouldStopAfterRoundHook;

        // Only one script: the tool_use. If the hook fails to
        // short-circuit, the loop would call `stream_simple` a
        // second time and the strict-mode provider panics.
        let scripts = vec![finalize_script(finalize_tool_use("tu-1", "ping"))];
        let mut agent = build_agent(scripts, vec![PingTool.into()]);

        let hook: ShouldStopAfterRoundHook = Arc::new(|| Box::pin(async { true }));
        agent.set_should_stop_after_round(Some(hook));

        // Sanity check: the turn completes without panicking.
        agent
            .run_single_turn("run ping".to_string())
            .await
            .expect("run_single_turn");
    }

    /// Minimal stand-in for the production `agent` builtin: forwards
    /// the task to [`ToolContext::spawn_agent`] with a configured
    /// [`SpawnMode`] and reports the result. Lets the retention and
    /// background-spawn tests exercise the real `spawn_agent` path
    /// without depending on `aj-tools`.
    #[derive(Clone)]
    struct SpawnTool {
        mode: crate::tool::SpawnMode,
        config: Option<tool::SpawnAgentConfig>,
        /// `(agent_id, task_id)` pairs recorded off
        /// [`crate::tool::SpawnResult::Started`] results.
        started: Arc<Mutex<Vec<(usize, usize)>>>,
    }

    impl SpawnTool {
        fn blocking() -> Self {
            Self {
                mode: crate::tool::SpawnMode::Blocking,
                config: None,
                started: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn background() -> (Self, Arc<Mutex<Vec<(usize, usize)>>>) {
            let started = Arc::new(Mutex::new(Vec::new()));
            (
                Self {
                    mode: crate::tool::SpawnMode::Background,
                    config: None,
                    started: Arc::clone(&started),
                },
                started,
            )
        }
    }

    #[derive(serde::Deserialize, schemars::JsonSchema)]
    struct SpawnInput {
        // The scripted tool-use carries empty arguments, so default the
        // task; the spawned sub-agent's prompt content is irrelevant to
        // retention.
        #[serde(default)]
        task: String,
    }

    impl ToolDefinition for SpawnTool {
        type Input = SpawnInput;

        fn name(&self) -> &'static str {
            "agent"
        }

        fn description(&self) -> &'static str {
            "Spawn a sub-agent"
        }

        fn runs_child_agent(&self) -> bool {
            true
        }

        async fn execute(
            &self,
            ctx: &mut dyn ToolContext,
            input: SpawnInput,
        ) -> Result<ToolOutcome, crate::BoxError> {
            let result = match &self.config {
                Some(config) => {
                    ctx.spawn_configured_agent(input.task, self.mode, config.clone())
                        .await?
                }
                None => ctx.spawn_agent(input.task, self.mode).await?,
            };
            match result {
                crate::tool::SpawnResult::Completed(spawned) => Ok(ToolOutcome {
                    structured_content: None,
                    content: vec![aj_models::types::UserContent::text(spawned.report.clone())],
                    details: ToolDetails::Text {
                        summary: format!("sub-agent {}", spawned.agent_id),
                        body: spawned.report,
                    },
                    is_error: false,
                }),
                crate::tool::SpawnResult::Started { agent_id, task_id } => {
                    self.started.lock().unwrap().push((agent_id, task_id));
                    let text = format!("agent {agent_id} started in background (task #{task_id})");
                    Ok(ToolOutcome {
                        structured_content: None,
                        content: vec![aj_models::types::UserContent::text(text.clone())],
                        details: ToolDetails::Text {
                            summary: text,
                            body: String::new(),
                        },
                        is_error: false,
                    })
                }
            }
        }
    }

    struct ChildRecordingProvider {
        scripted: ScriptedProvider,
        calls: Mutex<Vec<(ModelInfo, Context, SimpleStreamOptions)>>,
    }

    impl Provider for ChildRecordingProvider {
        fn stream(
            &self,
            _: &ModelInfo,
            _: &Context,
            _: &StreamOptions,
        ) -> AssistantMessageEventStream {
            panic!("runtime should use stream_simple")
        }

        fn stream_simple(
            &self,
            model: &ModelInfo,
            context: &Context,
            options: &SimpleStreamOptions,
        ) -> AssistantMessageEventStream {
            self.calls
                .lock()
                .unwrap()
                .push((model.clone(), context.clone(), options.clone()));
            self.scripted.stream_simple(model, context, options)
        }
    }

    #[tokio::test]
    async fn model_tool_capability_controls_requests_and_survives_switching_back() {
        let provider = Arc::new(ChildRecordingProvider {
            scripted: ScriptedProvider::from_event_vecs(vec![
                finalize_script(finalize_text("plain reply")),
                finalize_script(finalize_text("tools available")),
            ])
            .on_exhausted(ExhaustedBehavior::Panic),
            calls: Mutex::new(Vec::new()),
        });
        let mut agent = build_agent(Vec::new(), vec![PingTool.into()]);
        let mut model = scripted_model_info();
        model.supports_tools = false;
        agent.set_provider(
            Arc::<ChildRecordingProvider>::clone(&provider),
            Arc::new(model.clone()),
            StreamOptions::default(),
        );
        agent.run_single_turn("hello".into()).await.unwrap();
        assert!(provider.calls.lock().unwrap()[0].1.tools.is_empty());
        model.supports_tools = true;
        agent.set_provider(
            Arc::<ChildRecordingProvider>::clone(&provider),
            Arc::new(model),
            StreamOptions::default(),
        );
        agent.run_single_turn("hello again".into()).await.unwrap();
        let calls = provider.calls.lock().unwrap();
        assert_eq!(
            calls[1]
                .1
                .tools
                .iter()
                .map(|tool| tool.name.as_str())
                .collect::<Vec<_>>(),
            ["ping"]
        );
    }

    #[tokio::test]
    async fn ordinary_spawn_inherits_bundle_but_excludes_delegation_tools() {
        let provider = Arc::new(ChildRecordingProvider {
            scripted: ScriptedProvider::from_event_vecs(vec![
                finalize_script(finalize_tool_use("tu-1", "agent")),
                finalize_script(finalize_text("child report")),
                finalize_script(finalize_text("parent done")),
            ])
            .on_exhausted(ExhaustedBehavior::Panic),
            calls: Mutex::new(Vec::new()),
        });
        let mut oracle: ErasedToolDefinition = PingTool.into();
        oracle.name = "oracle".into();
        oracle.runs_child_agent = true;
        let mut tools = vec![SpawnTool::blocking().into(), oracle, PingTool.into()];
        for name in ["create_goal", "get_goal", "update_goal", "wait"] {
            let mut tool: ErasedToolDefinition = PingTool.into();
            tool.name = name.into();
            tools.push(tool);
        }
        let mut parent = build_agent(Vec::new(), tools);
        parent.enable_wait();
        parent.set_goal_control(
            Arc::new(|_, _, _| Box::pin(async { Ok(None) })),
            Arc::new(|_| Box::pin(async { Ok(0) })),
        );
        parent.provider = Arc::<ChildRecordingProvider>::clone(&provider);
        parent.stream_options.temperature = Some(0.75);
        parent.stream_options.session_id = Some("parent-cache".into());
        parent.set_default_thinking(Some(ThinkingConfig::Low));
        parent
            .run_single_turn("parent-only history".into())
            .await
            .unwrap();
        let child = parent.sub_agent_registry.get(1).unwrap();
        assert!(child.lock().await.goal_control.is_none());
        let calls = provider.calls.lock().unwrap();
        assert_eq!(calls.len(), 3);
        for (index, (model, context, options)) in calls.iter().enumerate() {
            assert_eq!(model.id, parent.model_info.id);
            assert_eq!(options.reasoning, ThinkingLevel::Low);
            assert_eq!(options.base.temperature, Some(0.75));
            assert_eq!(context.system_prompt.as_deref(), Some("test system prompt"));
            let names: Vec<_> = context
                .tools
                .iter()
                .map(|tool| tool.name.as_str())
                .collect();
            if index == 1 {
                assert_eq!(names, vec!["ping"]);
                assert_eq!(context.messages.len(), 1);
                assert_eq!(
                    options.base.session_id.as_deref(),
                    Some("parent-cache:sub:1")
                );
            } else {
                assert!(
                    names.contains(&"agent")
                        && names.contains(&"oracle")
                        && names.contains(&"ping")
                );
                assert_eq!(options.base.session_id.as_deref(), Some("parent-cache"));
            }
        }
    }

    #[tokio::test]
    async fn configured_spawn_uses_selected_bundle_and_retains_it_for_follow_up() {
        let provider = Arc::new(ChildRecordingProvider {
            scripted: ScriptedProvider::from_event_vecs(vec![
                finalize_script(finalize_text("selected report")),
                finalize_script(finalize_text("selected follow up")),
            ])
            .on_exhausted(ExhaustedBehavior::Panic),
            calls: Mutex::new(Vec::new()),
        });
        let mut model = scripted_model_info();
        model.id = "selected-model".into();
        model.provider = "selected-provider".into();
        let mut spawn = SpawnTool::blocking();
        let mut wait: ErasedToolDefinition = PingTool.into();
        wait.name = "wait".into();
        spawn.config = Some(tool::SpawnAgentConfig {
            provider: Arc::<ChildRecordingProvider>::clone(&provider),
            model_info: Arc::new(model),
            stream_options: StreamOptions {
                temperature: Some(0.25),
                max_tokens: Some(321),
                session_id: Some("selected-cache".into()),
                speed: Some(Speed::Fast),
                ..StreamOptions::default()
            },
            thinking: Some(ThinkingConfig::High),
            speed: Some(Speed::Fast),
            thinking_display: "visible".into(),
            tools: vec![PingTool.into(), wait],
            system_prompt_suffix: "\nselected suffix".into(),
        });
        let mut spawn: ErasedToolDefinition = spawn.into();
        spawn.name = "consult".into();
        let store = MemoryStore::default();
        let mut parent = build_agent_on(
            Arc::new(store.clone()),
            vec![
                finalize_script(finalize_tool_use("tu-1", "consult")),
                finalize_script(finalize_text("parent done")),
            ],
            vec![spawn],
        );
        let original_provider = Arc::clone(&parent.provider);
        let original_model = Arc::clone(&parent.model_info);
        let registry = SubAgentRegistry::default();
        parent.set_sub_agent_registry(registry.clone());
        let events = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&events);
        let _subscription = parent.subscribe(listener_from_sync(move |event| {
            captured.lock().unwrap().push(event.clone());
        }));
        parent
            .run_single_turn("private parent conversation".into())
            .await
            .unwrap();
        assert!(Arc::ptr_eq(&parent.provider, &original_provider));
        assert!(Arc::ptr_eq(&parent.model_info, &original_model));
        assert_eq!(parent.stream_options.temperature, None);
        assert_eq!(parent.default_thinking, None);
        assert_eq!(parent.speed, None);
        let child = registry.get(1).unwrap();
        let mut child = child.lock().await;
        // A host's replacement catalog must not broaden the retained child's
        // explicitly configured capabilities on its next provider request.
        let mut extra: ErasedToolDefinition = PingTool.into();
        extra.name = "extra".into();
        child.set_tools(vec![PingTool.into(), extra]);
        assert!(!child.tool_definitions.contains_key("extra"));
        child
            .prompt("follow up".into(), CancellationToken::new())
            .await
            .unwrap();
        let calls = provider.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        for (model, context, options) in calls.iter() {
            assert_eq!(model.id, "selected-model");
            assert_eq!(model.provider, "selected-provider");
            assert_eq!(options.base.temperature, Some(0.25));
            assert_eq!(options.base.max_tokens, Some(321));
            assert_eq!(options.base.speed, Some(Speed::Fast));
            assert_eq!(
                options.base.session_id.as_deref(),
                Some("selected-cache:sub:1")
            );
            assert_eq!(options.reasoning, ThinkingLevel::High);
            assert_eq!(
                context.system_prompt.as_deref(),
                Some("test system prompt\nselected suffix")
            );
            assert_eq!(
                context
                    .tools
                    .iter()
                    .map(|t| t.name.as_str())
                    .collect::<Vec<_>>(),
                vec!["ping"]
            );
            assert!(
                !serde_json::to_string(&context.messages)
                    .unwrap()
                    .contains("private parent conversation")
            );
        }
        assert_eq!(calls[0].1.messages.len(), 1);
        assert_eq!(calls[1].1.messages.len(), 3);
        let events = events.lock().unwrap();
        let stored = store.stored();
        assert!(stored.iter().any(|stored| matches!(stored,
            Stored::SubAgentStart(crate::store::SubAgentStart { child: 1, tool_name, settings, background: false, .. })
                if tool_name == "consult" && settings.model_id == "selected-model" && settings.provider == "selected-provider"
                && settings.thinking == "high" && settings.thinking_display == "visible" && settings.speed == "fast"
        )));
        assert!(stored.iter().any(|stored| matches!(
            stored,
            Stored::SubAgentEnd {
                parent: AgentId::Main,
                child: 1,
                report,
                conclusion: SubAgentConclusion::Completed,
            } if report == "selected report"
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            AgentEvent::ToolExecutionEnd {
                agent_id: AgentId::Main,
                is_error: false,
                ..
            }
        )));
        assert_eq!(
            tool_results(&parent)
                .iter()
                .map(|(_, body, error)| (body.as_str(), *error))
                .collect::<Vec<_>>(),
            [("selected report", false)]
        );
    }

    /// After a spawn, the parent's injected registry retains the
    /// sub-agent and the retained handle's transcript ends on the
    /// assistant report — i.e. the sub-agent is live and re-promptable,
    /// not dropped when `spawn_agent` returns.
    #[tokio::test]
    async fn spawn_agent_retains_sub_agent_in_registry() {
        use crate::SubAgentRegistry;
        use crate::message::{AgentMessage, AgentMessageKind};

        // The parent and the sub-agent share one `ScriptedProvider`,
        // so scripts are consumed in request order across both:
        //   0. parent emits the `agent` tool call,
        //   1. the sub-agent's single-turn text report,
        //   2. the parent's final text after the tool result.
        let scripts = vec![
            finalize_script(finalize_tool_use("tu-1", "agent")),
            finalize_script(finalize_text("sub report")),
            finalize_script(finalize_text("parent done")),
        ];

        let mut agent = build_agent(scripts, vec![SpawnTool::blocking().into()]);
        let registry = SubAgentRegistry::default();
        agent.set_sub_agent_registry(registry.clone());

        agent
            .run_single_turn("delegate work".to_string())
            .await
            .expect("run_single_turn");

        // The spawn allocated `Sub(1)`; its handle must outlive the
        // tool call and stay in the shared registry.
        assert_eq!(registry.ids(), vec![1]);
        let sub = registry.get(1).expect("sub-agent retained under id 1");

        let guard = sub.lock().await;
        let last = guard
            .messages()
            .last()
            .expect("sub-agent transcript is non-empty");
        assert!(
            matches!(
                last,
                AgentMessage {
                    kind: AgentMessageKind::Wire(Message::Assistant(_)),
                    ..
                }
            ),
            "sub-agent transcript should end on the assistant report, got {last:?}"
        );
    }

    /// A sub-agent retained in the registry is live and re-promptable:
    /// re-prompting its handle directly (the capability the binary
    /// exercises for steering) appends the new user message and the
    /// continuation assistant message onto its existing transcript.
    #[tokio::test]
    async fn re_prompting_retained_sub_agent_extends_its_transcript() {
        use crate::SubAgentRegistry;

        // One shared `ScriptedProvider` serves scripts in request order
        // across the parent and the sub-agent:
        //   0. parent emits the `agent` tool call,
        //   1. the sub-agent's initial single-turn report,
        //   2. the parent's final text after the tool result,
        //   3. the sub-agent's continuation reply to the re-prompt.
        let scripts = vec![
            finalize_script(finalize_tool_use("tu-1", "agent")),
            finalize_script(finalize_text("sub report")),
            finalize_script(finalize_text("parent done")),
            finalize_script(finalize_text("continuation")),
        ];

        let mut agent = build_agent(scripts, vec![SpawnTool::blocking().into()]);
        let registry = SubAgentRegistry::default();
        agent.set_sub_agent_registry(registry.clone());

        agent
            .run_single_turn("delegate work".to_string())
            .await
            .expect("run_single_turn");

        let sub = registry.get(1).expect("sub-agent retained under id 1");

        // Transcript length right after the initial spawn, so we can
        // assert the re-prompt grows it by exactly two messages.
        let len_after_spawn = {
            let guard = sub.lock().await;
            guard.messages().len()
        };

        // Re-prompt the retained handle directly.
        {
            let mut guard = sub.lock().await;
            guard
                .prompt("follow up".to_string(), CancellationToken::new())
                .await
                .expect("re-prompt");
        }

        let guard = sub.lock().await;
        let messages = guard.messages();

        assert_eq!(
            messages.len(),
            len_after_spawn + 2,
            "re-prompt should append the user message and the continuation reply"
        );

        // The transcript ends on the continuation assistant text.
        let last_text: String = match messages.last().and_then(|m| m.as_stored_wire()) {
            Some(Message::Assistant(a)) => a
                .content
                .iter()
                .filter_map(|c| match c {
                    AssistantContent::Text(t) => Some(t.text.as_str()),
                    _ => None,
                })
                .collect(),
            other => panic!("expected trailing assistant message, got {other:?}"),
        };
        assert_eq!(last_text, "continuation");

        // The re-prompt's user message appears in the transcript.
        let has_follow_up = messages.iter().any(|m| match m.as_stored_wire() {
            Some(Message::User(u)) => u.content.iter().any(|c| match c {
                aj_models::types::UserContent::Text(t) => t.text == "follow up",
                _ => false,
            }),
            _ => false,
        });
        assert!(
            has_follow_up,
            "transcript should contain the re-prompt user message"
        );
    }

    // ---- Background agent spawns ------------------------------------------

    /// A background spawn returns a `Started` result with both ids,
    /// retains the handle like a blocking spawn, still stores the run's
    /// end, and delivers the child's report as a completion
    /// notification.
    #[tokio::test]
    async fn background_spawn_delivers_report_notice() {
        use crate::SubAgentRegistry;

        // Script consumption is deterministic: the stop-after-round
        // hook ends the parent's turn right after the tool batch, so
        // only the detached child consumes script 1, and the wake
        // afterwards consumes script 2.
        let scripts = vec![
            finalize_script(finalize_tool_use("tu-1", "agent")),
            finalize_script(finalize_text("sub report")),
            finalize_script(finalize_text("reacted")),
        ];

        let (tool, started) = SpawnTool::background();
        let (mut agent, tasks, store) = build_agent_with_tasks(scripts, vec![tool.into()]);
        let sub_registry = SubAgentRegistry::default();
        agent.set_sub_agent_registry(sub_registry.clone());
        let stop_hook: crate::hooks::ShouldStopAfterRoundHook =
            Arc::new(|| Box::pin(async { true }));
        agent.set_should_stop_after_round(Some(stop_hook));

        // The binary's submit/wake gating keys off the `Agent*`
        // bracketing of the child's run; record it so the test pins
        // that contract for background initial runs.
        let sub_lifecycle: Arc<Mutex<Vec<&'static str>>> = Arc::new(Mutex::new(Vec::new()));
        let sub_lifecycle_clone = Arc::clone(&sub_lifecycle);
        // The detached driver owns the task lifecycle emissions.
        // Record them so the test catches a driver that stops
        // announcing the task before finishing it.
        let task_events: Arc<Mutex<Vec<(&'static str, TaskId)>>> = Arc::new(Mutex::new(Vec::new()));
        let task_events_clone = Arc::clone(&task_events);
        let _handle = agent.subscribe(listener_from_sync(move |event| match event {
            AgentEvent::AgentStart { agent_id, .. } if *agent_id == AgentId::Sub(1) => {
                sub_lifecycle_clone.lock().unwrap().push("start");
            }
            AgentEvent::AgentEnd { agent_id, .. } if *agent_id == AgentId::Sub(1) => {
                sub_lifecycle_clone.lock().unwrap().push("end");
            }
            AgentEvent::TaskStart { task_id, .. } => {
                task_events_clone.lock().unwrap().push(("start", *task_id));
            }
            AgentEvent::TaskEnd { task_id, .. } => {
                task_events_clone.lock().unwrap().push(("end", *task_id));
            }
            _ => {}
        }));

        agent
            .prompt("delegate".to_string(), CancellationToken::new())
            .await
            .expect("prompt");

        // The tool observed the Started result with both ids.
        assert_eq!(*started.lock().unwrap(), vec![(1, 1)]);
        // The handle is retained exactly like a blocking spawn's.
        assert_eq!(sub_registry.ids(), vec![1]);

        // Quiescence includes the driver's notification and terminal bus events,
        // not just its displayed status.
        assert!(tasks.quiesce(std::time::Duration::from_secs(5)).await);
        assert!(store.waiting(AgentId::Main).notifications() > 0);
        assert_eq!(tasks.status(1), Some(TaskStatus::Exited(Some(0))));
        assert_eq!(
            *task_events.lock().unwrap(),
            vec![("start", 1), ("end", 1)],
            "TaskStart precedes TaskEnd"
        );
        let sub_agent_ends: Vec<_> = store
            .stored()
            .into_iter()
            .filter_map(|stored| match stored {
                Stored::SubAgentEnd {
                    parent,
                    child,
                    report,
                    ..
                } => Some((parent, child, report)),
                _ => None,
            })
            .collect();
        assert_eq!(
            sub_agent_ends,
            vec![(AgentId::Main, 1, "sub report".to_string())]
        );
        // The detached run bracketed itself with `AgentStart(Sub 1)` /
        // `AgentEnd(Sub 1)` on the shared bus — while it ran, the
        // pump's running set covered it, so user submits to the
        // sub-agent stayed gated exactly like a blocking spawn's.
        assert_eq!(*sub_lifecycle.lock().unwrap(), vec!["start", "end"]);
        // A terminal task read surfaces the stored report.
        let (_, read) = tasks.read(1).expect("task readable");
        assert_eq!(read.report.as_deref(), Some("sub report"));

        // Wake drains the notification into the transcript.
        let outcome = agent
            .wake(CancellationToken::new())
            .await
            .expect("wake runs");
        assert_eq!(outcome, crate::WakeOutcome::Ran);

        let notice_text = agent
            .messages()
            .iter()
            .filter_map(user_text)
            .find(|t| t.starts_with("<task-notification>"))
            .expect("notice injected into transcript");
        assert_eq!(
            notice_text,
            "<task-notification>\nBackground task #1 finished: agent 1 — sub report\
             \n</task-notification>"
        );
    }

    /// A detached sub-agent failure reaches its owner as a failed task
    /// notification containing the child's error.
    #[tokio::test]
    async fn background_spawn_failure_delivers_failed_notice() {
        // The parent stops after launching the task. The detached child
        // consumes the error script, then the owner's wake consumes the
        // final script after draining the queued notification.
        let scripts = vec![
            finalize_script(finalize_tool_use("tu-1", "agent")),
            overflow_error_script(),
            finalize_script(finalize_text("reacted")),
        ];

        let (tool, started) = SpawnTool::background();
        let (mut agent, tasks, store) = build_agent_with_tasks(scripts, vec![tool.into()]);
        let stop_hook: crate::hooks::ShouldStopAfterRoundHook =
            Arc::new(|| Box::pin(async { true }));
        agent.set_should_stop_after_round(Some(stop_hook));

        agent
            .prompt("delegate".to_string(), CancellationToken::new())
            .await
            .expect("parent prompt");
        assert_eq!(*started.lock().unwrap(), vec![(1, 1)]);

        assert!(tasks.quiesce(std::time::Duration::from_secs(5)).await);
        assert!(store.waiting(AgentId::Main).notifications() > 0);
        assert_eq!(tasks.status(1), Some(TaskStatus::Exited(Some(1))));
        let conclusions: Vec<_> = store
            .stored()
            .into_iter()
            .filter_map(|stored| match stored {
                Stored::SubAgentEnd { conclusion, .. } => Some(conclusion),
                _ => None,
            })
            .collect();
        assert_eq!(conclusions, vec![SubAgentConclusion::Failed]);
        let (_, read) = tasks.read(1).expect("task readable");
        assert_eq!(
            read.report.as_deref(),
            Some("sub-agent failed: prompt is too long: 250000 tokens > 200000 maximum")
        );

        let outcome = agent
            .wake(CancellationToken::new())
            .await
            .expect("wake runs");
        assert_eq!(outcome, crate::WakeOutcome::Ran);

        let notification = agent
            .messages()
            .iter()
            .find_map(|message| match &message.kind {
                crate::message::AgentMessageKind::TaskNotification(notification) => {
                    Some(notification)
                }
                crate::message::AgentMessageKind::Wire(_)
                | crate::message::AgentMessageKind::ToolActivity(_)
                | crate::message::AgentMessageKind::InternalContext(_) => None,
            })
            .expect("failure notification delivered");
        assert_eq!(notification.kind, TaskNotificationKind::Agent);
        assert_eq!(notification.outcome, TaskOutcome::Failed { code: None });
        assert_eq!(
            notification.body,
            "Background task #1 finished: agent 1 — sub-agent failed: prompt is too long: \
             250000 tokens > 200000 maximum"
        );
    }

    /// Killing an agent-backed task cancels the child's run through
    /// the task token: the run aborts, the task ends `Killed` with a
    /// kill notice, and the sub-agent handle stays retained (it's
    /// re-promptable per the steering contract).
    #[tokio::test]
    async fn killing_background_agent_task_cancels_child_run() {
        use crate::SubAgentRegistry;

        // The child's script stalls before its terminal event so the
        // kill lands mid-inference; on cancel the scripted provider
        // emits an aborted terminal and the run errors out.
        let scripts = vec![
            ProviderScript::from_events(finalize_script(finalize_tool_use("tu-1", "agent"))),
            ProviderScript::new().push(
                std::time::Duration::from_secs(30),
                AssistantMessageEvent::Done {
                    reason: DoneReason::Stop,
                    message: finalize_text("never delivered"),
                },
            ),
        ];

        let (tool, started) = SpawnTool::background();
        let waiting = MemoryStore::default();
        let tasks = TaskRegistry::new(Arc::new(waiting.clone()));
        let mut agent = build_agent_from(
            Arc::new(waiting.clone()),
            tasks.clone(),
            scripts,
            vec![tool.into()],
            Vec::new(),
        );
        let sub_registry = SubAgentRegistry::default();
        agent.set_sub_agent_registry(sub_registry.clone());
        let stop_hook: crate::hooks::ShouldStopAfterRoundHook =
            Arc::new(|| Box::pin(async { true }));
        agent.set_should_stop_after_round(Some(stop_hook));

        agent
            .prompt("delegate".to_string(), CancellationToken::new())
            .await
            .expect("prompt");
        assert_eq!(*started.lock().unwrap(), vec![(1, 1)]);

        // Kill through the registry — the same path task_stop and the
        // TUI's kill action take.
        assert!(tasks.kill(1));
        let status =
            tokio::time::timeout(std::time::Duration::from_secs(10), tasks.wait_terminal(1))
                .await
                .expect("driver reacts to the kill promptly");
        assert_eq!(status, Some(TaskStatus::Killed));
        // A killed run stores no report — the status line already
        // says everything a terminal read needs.
        let (_, read) = tasks.read(1).expect("task readable");
        assert_eq!(read.report, None);

        let notices = waiting.notifications(AgentId::Main);
        assert_eq!(notices.len(), 1);
        assert_eq!(
            notices[0].body,
            "Background task #1 finished: agent 1 — killed"
        );
        // The kill stops the run, not the agent: the handle stays in
        // the registry.
        assert!(sub_registry.get(1).is_some());
    }

    // ---- Task-notification drain points ----------------------------------------

    /// The projected user-facing text of an [`AgentMessage`], `None`
    /// for other roles.
    ///
    /// Goes through [`AgentMessage::to_projected_wire`] so a typed task
    /// notification yields its model-facing framing (a user message),
    /// letting these tests assert the byte-identical projected text
    /// alongside real user prompts.
    fn user_text(message: &AgentMessage) -> Option<String> {
        match message.to_projected_wire(TaskNotification::as_stored) {
            Some(Message::User(u)) => Some(
                u.content
                    .iter()
                    .filter_map(|c| match c {
                        aj_models::types::UserContent::Text(t) => Some(t.text.as_str()),
                        _ => None,
                    })
                    .collect(),
            ),
            _ => None,
        }
    }

    fn bash_notice(owner: AgentId, task_id: usize, body: &str) -> TaskNotice {
        TaskNotice {
            owner,
            task_id,
            kind: TaskKind::Bash {
                command: "cargo build".to_string(),
            },
            label: "cargo build".to_string(),
            status: TaskStatus::Exited(Some(0)),
            body: body.to_string(),
        }
    }

    /// Idle drain point: a notification queued while the agent is idle is
    /// injected as a `<task-notification>` user message *before* the
    /// user's new prompt, and stored like any other message.
    #[tokio::test]
    async fn queued_notice_drains_before_prompt_user_message() {
        let scripts = vec![finalize_script(finalize_text("ok"))];
        let (mut agent, registry, store) = build_agent_with_tasks(scripts, Vec::new());
        registry.push_notice(bash_notice(
            AgentId::Main,
            3,
            "Background task #3 finished: cargo build — exit code 0",
        ));

        agent
            .prompt("hello".to_string(), CancellationToken::new())
            .await
            .expect("prompt");

        let expected = vec![
            "<task-notification>\nBackground task #3 finished: cargo build — exit code 0\
             \n</task-notification>"
                .to_string(),
            "hello".to_string(),
        ];
        let stored: Vec<String> = stored_messages(&store)
            .iter()
            .filter_map(user_text)
            .collect();
        assert_eq!(stored, expected);

        // The queue is consumed and the notification is on the transcript.
        assert_eq!(store.waiting(AgentId::Main).notifications(), 0);
        let first = user_text(&agent.messages()[0]).expect("first transcript message is user");
        assert!(first.starts_with("<task-notification>"));
    }

    /// The drained notification is stored as the typed
    /// `AgentMessageKind::TaskNotification`, carrying the label, kind,
    /// outcome (mapped from the status), and the trimmed body, rather
    /// than as a tagged user wire message.
    #[tokio::test]
    async fn drain_produces_typed_task_notification() {
        use crate::message::{AgentMessageKind, TaskNotificationKind, TaskOutcome};

        let scripts = vec![finalize_script(finalize_text("ok"))];
        let (mut agent, registry, _) = build_agent_with_tasks(scripts, Vec::new());
        registry.push_notice(TaskNotice {
            owner: AgentId::Main,
            task_id: 4,
            kind: TaskKind::Bash {
                command: "cargo test".to_string(),
            },
            label: "cargo test".to_string(),
            status: TaskStatus::Exited(Some(2)),
            // Trailing whitespace must be trimmed off the stored body.
            body: "exit code 2\n\n".to_string(),
        });

        agent
            .prompt("hi".to_string(), CancellationToken::new())
            .await
            .expect("prompt");

        match &agent.messages()[0].kind {
            AgentMessageKind::TaskNotification(n) => {
                assert_eq!(n.label, "cargo test");
                assert_eq!(n.kind, TaskNotificationKind::Bash);
                assert_eq!(n.outcome, TaskOutcome::Failed { code: Some(2) });
                assert_eq!(n.body, "exit code 2");
            }
            other => panic!("expected TaskNotification, got {other:?}"),
        }
    }

    /// An agent-backed task has no process exit code. Its detached driver
    /// records a failure as `Exited(Some(1))` only to reuse the shared
    /// process status rendering, so the persisted outcome must drop that
    /// fabricated code: `Failed { code: None }`, not `Failed { code:
    /// Some(1) }`. Otherwise export renders a misleading "(exit 1)". The
    /// Bash path above keeps its real exit code, so this pins the
    /// kind-aware split.
    #[tokio::test]
    async fn drain_maps_agent_failure_to_codeless_outcome() {
        use crate::message::AgentMessageKind;

        let scripts = vec![finalize_script(finalize_text("ok"))];
        let (mut agent, registry, _) = build_agent_with_tasks(scripts, Vec::new());
        registry.push_notice(TaskNotice {
            owner: AgentId::Main,
            task_id: 7,
            kind: TaskKind::Agent {
                agent_id: 2,
                task: "investigate".to_string(),
            },
            label: "investigate".to_string(),
            // The driver stamps a failed agent run as Exited(Some(1)).
            status: TaskStatus::Exited(Some(1)),
            body: "sub-agent failed: boom".to_string(),
        });

        agent
            .prompt("hi".to_string(), CancellationToken::new())
            .await
            .expect("prompt");

        match &agent.messages()[0].kind {
            AgentMessageKind::TaskNotification(n) => {
                assert_eq!(n.kind, TaskNotificationKind::Agent);
                assert_eq!(n.outcome, TaskOutcome::Failed { code: None });
            }
            other => panic!("expected TaskNotification, got {other:?}"),
        }
    }

    /// Tool that queues a task notification for `Main` through the
    /// shared registry, standing in for a background driver finishing
    /// while a tool batch runs.
    #[derive(Clone)]
    struct FinishTaskTool;

    impl ToolDefinition for FinishTaskTool {
        type Input = PingInput;

        fn name(&self) -> &'static str {
            "finish_task"
        }

        fn description(&self) -> &'static str {
            "Test tool that queues a task notification"
        }

        async fn execute(
            &self,
            ctx: &mut dyn ToolContext,
            _input: PingInput,
        ) -> Result<ToolOutcome, crate::BoxError> {
            ctx.task_registry().push_notice(TaskNotice {
                owner: AgentId::Main,
                task_id: 1,
                kind: TaskKind::Bash {
                    command: "sleep 1".to_string(),
                },
                label: "sleep 1".to_string(),
                status: TaskStatus::Exited(Some(0)),
                body: "Background task #1 finished: sleep 1 — exit code 0".to_string(),
            });
            Ok(ToolOutcome {
                structured_content: None,
                content: vec![aj_models::types::UserContent::text("queued".to_string())],
                details: ToolDetails::Text {
                    summary: "finish_task".to_string(),
                    body: "queued".to_string(),
                },
                is_error: false,
            })
        }
    }

    /// Mid-turn drain point: a notification queued while a tool batch runs is
    /// injected after the batch's tool results and before the next
    /// inference step.
    #[tokio::test]
    async fn notice_queued_mid_run_drains_after_tool_batch() {
        let scripts = vec![
            finalize_script(finalize_tool_use("tu-1", "finish_task")),
            finalize_script(finalize_text("done")),
        ];
        let (mut agent, _, store) = build_agent_with_tasks(scripts, vec![FinishTaskTool.into()]);
        let (_handle, captured) = see(&agent, &store);

        agent
            .prompt("go".to_string(), CancellationToken::new())
            .await
            .expect("prompt");

        let events = captured.lock().unwrap().clone();
        let tool_end_idx = events
            .iter()
            .position(|e| matches!(e.announced(), Some(AgentEvent::ToolExecutionEnd { .. })))
            .expect("tool batch finished");
        let notice_end_idx = events
            .iter()
            .position(|e| {
                let text = e.stored_message().and_then(user_text);
                text.is_some_and(|t| t.starts_with("<task-notification>"))
            })
            .expect("notice user message stored");
        let second_inference_idx = events
            .iter()
            .enumerate()
            .filter(|(_, e)| matches!(e.announced(), Some(AgentEvent::MessageStart { .. })))
            .map(|(i, _)| i)
            .nth(1)
            .expect("second inference started");

        assert!(
            tool_end_idx < notice_end_idx && notice_end_idx < second_inference_idx,
            "notice must land after the tool batch and before the next inference \
             (tool_end={tool_end_idx}, notice={notice_end_idx}, \
             inference={second_inference_idx})"
        );

        // Body shape: the pre-rendered body verbatim inside the tag,
        // with the tag delimiters on their own lines.
        let message = events[notice_end_idx].stored_message().unwrap();
        assert_eq!(
            user_text(message).unwrap(),
            "<task-notification>\nBackground task #1 finished: sleep 1 — exit code 0\
             \n</task-notification>"
        );
        assert_eq!(store.waiting(AgentId::Main).notifications(), 0);
    }

    /// Sub-agent runs share the prompt-top drain: notifications owned by the
    /// sub-agent land at the start of its run, while other owners'
    /// queues are untouched.
    #[tokio::test]
    async fn sub_agent_drains_its_own_notices_at_run_start() {
        let scripts = vec![finalize_script(finalize_text("sub done"))];
        let (mut agent, registry, store) = build_agent_with_tasks(scripts, Vec::new());
        start_sub_agent(&mut agent, 2).await;

        registry.push_notice(bash_notice(AgentId::Sub(2), 5, "task #5 done"));
        registry.push_notice(bash_notice(AgentId::Main, 6, "task #6 done"));

        agent
            .run_single_turn("work".to_string())
            .await
            .expect("run_single_turn");

        let stored: Vec<(AgentId, String)> = store
            .messages()
            .iter()
            .filter_map(|(agent, message)| Some((*agent, user_text(message)?)))
            .collect();
        assert_eq!(
            stored,
            vec![
                (
                    AgentId::Sub(2),
                    "<task-notification>\ntask #5 done\n</task-notification>".to_string()
                ),
                (AgentId::Sub(2), "work".to_string()),
            ]
        );
        // The other owner's queue is untouched.
        assert!(store.waiting(AgentId::Main).notifications() > 0);
        assert_eq!(store.waiting(AgentId::Sub(2)).notifications(), 0);
    }

    // ---- Agent::wake ------------------------------------------------------

    /// A wake drains the queued notifications and runs a full turn with the
    /// same event bracketing every turn gets: AgentStart,
    /// the stored notification, the assistant
    /// stream and its stored response, AgentEnd.
    #[tokio::test]
    async fn wake_drains_notices_and_runs_bracketed_turn() {
        let scripts = vec![finalize_script(finalize_text("reacted"))];
        let (mut agent, registry, store) = build_agent_with_tasks(scripts, Vec::new());
        registry.push_notice(bash_notice(
            AgentId::Main,
            2,
            "Background task #2 finished: cargo build — exit code 0",
        ));

        let (_handle, recorded) = observe_with(&agent, &store);

        let outcome = agent
            .wake(CancellationToken::new())
            .await
            .expect("wake runs the turn");
        assert_eq!(outcome, crate::WakeOutcome::Ran);

        let events = recorded.lock().unwrap().clone();
        assert_eq!(
            events,
            vec![
                EventLabel::AgentStart(AgentId::Main),
                EventLabel::Stored {
                    agent_id: AgentId::Main,
                    kind: "TaskNotification",
                },
                EventLabel::MessageStart(AgentId::Main),
                EventLabel::MessageStream {
                    agent_id: AgentId::Main,
                    event_kind: "start",
                },
                EventLabel::MessageStream {
                    agent_id: AgentId::Main,
                    event_kind: "done",
                },
                EventLabel::Stored {
                    agent_id: AgentId::Main,
                    kind: "Assistant",
                },
                EventLabel::AgentEnd(AgentId::Main),
            ],
            "unexpected event sequence: {events:#?}"
        );

        // The drained notification is the turn's user-role message.
        let first = user_text(&agent.messages()[0]).expect("first message is the notice");
        assert!(first.starts_with("<task-notification>\nBackground task #2"));
        assert_eq!(store.waiting(AgentId::Main).notifications(), 0);
    }

    /// An empty queue makes wake a pure no-op: `Empty` outcome, no
    /// events, no inference (the strict-mode provider would panic on
    /// an unscripted inference).
    #[tokio::test]
    async fn wake_on_empty_queue_returns_empty_without_events() {
        let (mut agent, _, store) = build_agent_with_tasks(Vec::new(), Vec::new());
        let (_handle, recorded) = observe_with(&agent, &store);

        let outcome = agent
            .wake(CancellationToken::new())
            .await
            .expect("empty wake succeeds");
        assert_eq!(outcome, crate::WakeOutcome::Empty);
        assert!(
            recorded.lock().unwrap().is_empty(),
            "empty wake must neither announce nor store: {:#?}",
            recorded.lock().unwrap()
        );
        assert!(agent.messages().is_empty());
    }

    // ---- steering / follow-up queues --------------------------------------

    /// Tool that enqueues a steering message for `Main` through the
    /// session's store while it runs, standing in for the user
    /// pressing Alt+Enter during a tool batch.
    #[derive(Clone)]
    struct SteerTool {
        queues: MemoryStore,
    }

    impl ToolDefinition for SteerTool {
        type Input = PingInput;

        fn name(&self) -> &'static str {
            "steer_tool"
        }

        fn description(&self) -> &'static str {
            "Test tool that enqueues a steering message"
        }

        async fn execute(
            &self,
            _ctx: &mut dyn ToolContext,
            _input: PingInput,
        ) -> Result<ToolOutcome, crate::BoxError> {
            self.queues.steer(AgentId::Main, "steer now");
            Ok(ToolOutcome {
                structured_content: None,
                content: vec![aj_models::types::UserContent::text("ok".to_string())],
                details: ToolDetails::Text {
                    summary: "steer_tool".to_string(),
                    body: "ok".to_string(),
                },
                is_error: false,
            })
        }
    }

    /// In-loop steering drain: a message queued while a tool batch runs
    /// is injected as a user message after the batch's tool results and
    /// before the next inference, and a `QueueUpdate` announces the
    /// now-empty queue.
    #[tokio::test]
    async fn steering_queued_mid_batch_drains_after_tool_batch() {
        let queues = MemoryStore::default();
        let scripts = vec![
            finalize_script(finalize_tool_use("tu-1", "steer_tool")),
            finalize_script(finalize_text("done")),
        ];
        let mut agent = build_agent_on(
            Arc::new(queues.clone()),
            scripts,
            vec![
                SteerTool {
                    queues: queues.clone(),
                }
                .into(),
            ],
        );
        let (_handle, captured) = see(&agent, &queues);

        agent
            .prompt("go".to_string(), CancellationToken::new())
            .await
            .expect("prompt");

        let events = captured.lock().unwrap().clone();
        let tool_end_idx = events
            .iter()
            .position(|e| matches!(e.announced(), Some(AgentEvent::ToolExecutionEnd { .. })))
            .expect("tool batch finished");
        let steer_end_idx = events
            .iter()
            .position(|e| {
                let text = e.stored_message().and_then(user_text);
                text.is_some_and(|t| t == "steer now")
            })
            .expect("steering user message stored");
        let second_inference_idx = events
            .iter()
            .enumerate()
            .filter(|(_, e)| matches!(e.announced(), Some(AgentEvent::MessageStart { .. })))
            .map(|(i, _)| i)
            .nth(1)
            .expect("second inference started");
        assert!(
            tool_end_idx < steer_end_idx && steer_end_idx < second_inference_idx,
            "steering must land after the tool batch and before the next inference \
             (tool_end={tool_end_idx}, steer={steer_end_idx}, \
             inference={second_inference_idx})"
        );

        // A QueueUpdate announcing the drained (now-empty) queue follows
        // the injected message.
        let queue_update_idx = events
            .iter()
            .position(|e| matches!(e.announced(), Some(AgentEvent::QueueUpdate { .. })))
            .expect("QueueUpdate emitted on drain");
        assert!(steer_end_idx < queue_update_idx);
        let Some(AgentEvent::QueueUpdate {
            steering,
            follow_up,
            ..
        }) = events[queue_update_idx].announced()
        else {
            unreachable!()
        };
        assert!(steering.is_empty() && follow_up.is_empty());
        assert!(queues.waiting(AgentId::Main).is_empty());
    }

    /// Wake delivers a queued follow-up: with no task notifications but a
    /// pending follow-up, `wake` runs a bracketed turn whose user
    /// message is the queued text, then the queue is empty. This is the
    /// path the binary's turn-completion trigger drives when a turn
    /// finishes with a follow-up pending.
    #[tokio::test]
    async fn wake_delivers_queued_follow_up() {
        let queues = MemoryStore::default();
        let scripts = vec![finalize_script(finalize_text("on it"))];
        let mut agent = build_agent_on(Arc::new(queues.clone()), scripts, Vec::new());
        queues.follow_up(AgentId::Main, "then clean up the temp files");

        let outcome = agent
            .wake(CancellationToken::new())
            .await
            .expect("wake runs the queued follow-up");
        assert_eq!(outcome, crate::WakeOutcome::Ran);

        let stored: Vec<String> = stored_messages(&queues)
            .iter()
            .filter_map(user_text)
            .collect();
        assert_eq!(stored, vec!["then clean up the temp files".to_string()]);
        let first = user_text(&agent.messages()[0]).expect("first message is the follow-up");
        assert_eq!(first, "then clean up the temp files");
        assert!(queues.waiting(AgentId::Main).is_empty());
    }

    /// A session store that notes each call in `calls`, and refuses the
    /// message call numbered `refuse`, counted from zero, as a session
    /// whose store is busy does.
    #[derive(Default)]
    struct TestStore {
        calls: Arc<Mutex<Vec<String>>>,
        /// The turn ends the store was told of.
        ends: Arc<Mutex<Vec<(AgentId, crate::store::TurnEnd)>>>,
        messages: std::sync::atomic::AtomicUsize,
        refuse: Option<usize>,
        /// Whether the end of a sub-agent's run is refused.
        refuse_run_end: bool,
        /// What waits. An item it takes is stored as any message is, so
        /// the refused call can be the one that takes it.
        waiting: MemoryStore,
    }

    impl TestStore {
        fn refusing(message: usize) -> Arc<Self> {
            Arc::new(Self {
                refuse: Some(message),
                ..Self::default()
            })
        }

        fn note(&self, call: String) -> u64 {
            let mut calls = self.calls.lock().unwrap();
            calls.push(call);
            u64::try_from(calls.len()).expect("fits u64")
        }
    }

    fn message_label(agent: AgentId, message: &AgentMessage) -> String {
        let role = match message.as_stored_wire() {
            Some(Message::User(_)) => "user",
            Some(Message::Assistant(_)) => "assistant",
            Some(Message::ToolResult(_)) => "tool result",
            None => "other",
        };
        format!("{agent:?} {role}")
    }

    impl crate::store::SessionStore for TestStore {
        fn turn_started(&self, _: AgentId) -> crate::store::StoreFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }

        fn turn_ended(
            &self,
            agent: AgentId,
            end: crate::store::TurnEnd,
        ) -> crate::store::StoreFuture<'_, ()> {
            self.ends.lock().unwrap().push((agent, end));
            Box::pin(async { Ok(()) })
        }

        fn message<'a>(
            &'a self,
            agent: AgentId,
            message: &'a AgentMessage,
        ) -> crate::store::StoreFuture<'a, u64> {
            Box::pin(async move {
                let n = self
                    .messages
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if self.refuse == Some(n) {
                    return Err("store busy".into());
                }
                Ok(self.note(format!("store {}", message_label(agent, message))))
            })
        }

        fn sub_agent_response<'a>(
            &'a self,
            child: usize,
            message: &'a AgentMessage,
            _: &'a crate::SubAgentOutcome,
            _: Option<&'a AgentMessage>,
        ) -> crate::store::StoreFuture<'a, bool> {
            Box::pin(async move {
                if self.refuse_run_end {
                    return Err("store busy".into());
                }
                self.message(AgentId::Sub(child), message).await?;
                self.note(format!("store end of {child}"));
                Ok(true)
            })
        }

        fn sub_agent_start<'a>(
            &'a self,
            start: &'a crate::store::SubAgentStart,
        ) -> crate::store::StoreFuture<'a, u64> {
            Box::pin(async move { Ok(self.note(format!("store start of {}", start.child))) })
        }

        fn sub_agent_end<'a>(
            &'a self,
            _: AgentId,
            child: usize,
            _: SubAgentConclusion,
            _: &'a str,
            _notification: Option<&'a AgentMessage>,
        ) -> crate::store::StoreFuture<'a, Option<u64>> {
            Box::pin(async move {
                if self.refuse_run_end {
                    return Err("store busy".into());
                }
                Ok(Some(self.note(format!("store end of {child}"))))
            })
        }

        fn code_mode_store<'a>(
            &'a self,
            _: AgentId,
            _: &'a std::collections::BTreeMap<String, serde_json::Value>,
        ) -> crate::store::StoreFuture<'a, u64> {
            Box::pin(async move { Ok(self.note("store code mode".into())) })
        }

        fn waiting(&self, agent: AgentId) -> crate::queue::WaitingList {
            self.waiting.waiting(agent)
        }

        fn take_waiting(
            &self,
            agent: AgentId,
            kind: crate::queue::WaitingKind,
        ) -> crate::store::StoreFuture<'_, Option<AgentMessage>> {
            Box::pin(async move {
                let Some(item) = self.waiting.waiting(agent).next(kind).cloned() else {
                    return Ok(None);
                };
                let message = item.into_message();
                self.message(agent, &message).await?;
                self.waiting.delivered(agent, message.id());
                Ok(Some(message))
            })
        }
    }

    /// Everything durable is stored, in order, by the agent and by the
    /// sub-agent it spawns, which stores through the same store. None of
    /// it is announced: a reader is given the entry.
    #[tokio::test]
    async fn an_agent_stores_what_is_durable_and_announces_none_of_it() {
        let scripts = vec![
            finalize_script(finalize_tool_use("tu-1", "agent")),
            finalize_script(finalize_text("sub report")),
            finalize_script(finalize_text("parent done")),
        ];
        let store = Arc::new(TestStore::default());
        let mut agent = build_agent_on(
            Arc::<TestStore>::clone(&store),
            scripts,
            vec![SpawnTool::blocking().into()],
        );

        agent
            .prompt("delegate work".to_string(), CancellationToken::new())
            .await
            .expect("prompt");

        let durable = [
            "Main user",
            "Main assistant",
            "start of 1",
            "Sub(1) user",
            "Sub(1) assistant",
            "end of 1",
            "Main tool result",
            "Main assistant",
        ];
        let expected: Vec<String> = durable.iter().map(|item| format!("store {item}")).collect();
        assert_eq!(*store.calls.lock().unwrap(), expected);
    }

    /// A store that refuses the end of a sub-agent's run fails the turn of
    /// the agent whose call waited for it. The refusal is not a tool error:
    /// neither the final response nor the run end is stored, the call gets
    /// no result, and the model is not asked to go on.
    #[tokio::test]
    async fn a_run_end_whose_commit_is_refused_fails_the_parents_turn() {
        let scripts = vec![
            finalize_script(finalize_tool_use("tu-1", "agent")),
            finalize_script(finalize_text("sub report")),
            finalize_script(finalize_text("never asked")),
        ];
        let store = Arc::new(TestStore {
            refuse_run_end: true,
            ..TestStore::default()
        });
        let mut agent = build_agent_on(
            Arc::<TestStore>::clone(&store),
            scripts,
            vec![SpawnTool::blocking().into()],
        );

        let refused = agent
            .prompt("delegate work".to_string(), CancellationToken::new())
            .await;
        assert!(
            matches!(refused, Err(crate::TurnError::Fatal(_))),
            "{refused:?}"
        );
        let durable = ["Main user", "Main assistant", "start of 1", "Sub(1) user"];
        let expected: Vec<String> = durable.iter().map(|item| format!("store {item}")).collect();
        assert_eq!(*store.calls.lock().unwrap(), expected);
        let ends = [(AgentId::Sub(1), crate::store::TurnEnd::Failed)];
        let failed = (AgentId::Main, crate::store::TurnEnd::Failed);
        assert_eq!(*store.ends.lock().unwrap(), [&ends[..], &[failed]].concat());
    }

    /// An agent tells the store that its turn ended and how, once, before
    /// it announces the end.
    #[tokio::test]
    async fn an_agent_tells_the_store_how_its_turn_ended_before_it_announces_it() {
        use crate::store::TurnEnd;
        let fired = CancellationToken::new();
        fired.cancel();
        let cases = [
            (None, CancellationToken::new(), TurnEnd::Finished),
            // Message 0 is the prompt, message 1 the response.
            (Some(1), CancellationToken::new(), TurnEnd::Failed),
            (None, fired, TurnEnd::Cancelled),
        ];
        for (refuse, cancel, expected) in cases {
            let store = Arc::new(TestStore {
                refuse,
                ..TestStore::default()
            });
            let mut agent = build_agent_on(
                Arc::<TestStore>::clone(&store),
                vec![finalize_script(finalize_text("done"))],
                Vec::new(),
            );
            let told = Arc::clone(&store.ends);
            let at_announcement = Arc::new(Mutex::new(None));
            let seen = Arc::clone(&at_announcement);
            let _handle = agent.subscribe(listener_from_sync(move |event| {
                if matches!(event, AgentEvent::AgentEnd { .. }) {
                    *seen.lock().unwrap() = Some(told.lock().unwrap().clone());
                }
            }));

            let _ = agent.prompt("hello".to_string(), cancel).await;
            let ends = vec![(AgentId::Main, expected)];
            assert_eq!(*at_announcement.lock().unwrap(), Some(ends.clone()));
            assert_eq!(*store.ends.lock().unwrap(), ends);
        }
    }

    /// A response the store refuses is not held, and the turn ends.
    #[tokio::test]
    async fn a_response_whose_commit_is_refused_ends_the_turn_unheld() {
        // Message 0 is the prompt, message 1 the response.
        let store = TestStore::refusing(1);
        let mut agent = build_agent_on(
            Arc::<TestStore>::clone(&store),
            vec![finalize_script(finalize_text("lost"))],
            Vec::new(),
        );

        let refused = agent
            .prompt("hello".to_string(), CancellationToken::new())
            .await;
        assert!(
            matches!(refused, Err(crate::TurnError::Fatal(_))),
            "{refused:?}"
        );
        assert_eq!(*store.calls.lock().unwrap(), ["store Main user"]);
        assert_eq!(agent.messages().len(), 1, "the transcript holds the prompt");
        assert_eq!(user_text(&agent.messages()[0]).as_deref(), Some("hello"));
    }

    /// An accepted input whose commit is refused is still accepted: it
    /// stays waiting in the store, the agent holds nothing of it, and the
    /// next turn delivers it.
    #[tokio::test]
    async fn an_input_whose_commit_is_refused_stays_queued() {
        let store = TestStore::refusing(0);
        let queues = store.waiting.clone();
        let mut agent = build_agent_on(
            store,
            vec![finalize_script(finalize_text("on it"))],
            Vec::new(),
        );
        queues.follow_up(AgentId::Main, "the prompt");

        let refused = agent.wake(CancellationToken::new()).await;
        assert!(
            matches!(refused, Err(crate::TurnError::Fatal(_))),
            "{refused:?}"
        );
        assert!(agent.messages().is_empty(), "nothing was stored");
        let (_, waiting) = queues.waiting(AgentId::Main).input().expect("it waits");
        assert_eq!(waiting.text(), "the prompt");

        let outcome = agent.wake(CancellationToken::new()).await.expect("wake");
        assert_eq!(outcome, crate::WakeOutcome::Ran);
        assert_eq!(
            user_text(&agent.messages()[0]).as_deref(),
            Some("the prompt")
        );
        assert!(queues.waiting(AgentId::Main).is_empty());
    }

    /// The same for a task notification.
    #[tokio::test]
    async fn a_notification_whose_commit_is_refused_stays_queued() {
        let store = TestStore::refusing(0);
        let registry = TaskRegistry::new(Arc::new(store.waiting.clone()));
        let mut agent = build_agent_from(
            Arc::<TestStore>::clone(&store),
            registry.clone(),
            vec![ProviderScript::from_events(finalize_script(finalize_text(
                "ok",
            )))],
            Vec::new(),
            Vec::new(),
        );
        registry.push_notice(bash_notice(AgentId::Main, 2, "Background task #2 finished"));

        let refused = agent.wake(CancellationToken::new()).await;
        assert!(
            matches!(refused, Err(crate::TurnError::Fatal(_))),
            "{refused:?}"
        );
        assert_eq!(store.waiting(AgentId::Main).notifications(), 1);

        agent.wake(CancellationToken::new()).await.expect("wake");
        assert_eq!(store.waiting(AgentId::Main).notifications(), 0);
        assert_eq!(agent.messages().len(), 2);
    }

    /// A wake turn (driven by `Agent::wake` to deliver a queued
    /// follow-up) drains steering mid-turn just like a prompt turn, even
    /// when it makes only a single tool call. Steering queued while that
    /// one tool runs lands after the tool result and before the next
    /// inference. The wake and prompt paths share `execute_turn`, so the
    /// mid-turn drain applies regardless of how the turn started.
    #[tokio::test]
    async fn steering_drains_mid_wake_turn_with_single_tool_call() {
        let queues = MemoryStore::default();
        // A pending follow-up is what makes `wake` run a turn at all.
        queues.follow_up(AgentId::Main, "the follow-up");

        let scripts = vec![
            finalize_script(finalize_tool_use("tu-1", "steer_tool")),
            finalize_script(finalize_text("done")),
        ];
        let mut agent = build_agent_on(
            Arc::new(queues.clone()),
            scripts,
            vec![
                SteerTool {
                    queues: queues.clone(),
                }
                .into(),
            ],
        );
        let (_handle, captured) = see(&agent, &queues);

        let outcome = agent
            .wake(CancellationToken::new())
            .await
            .expect("wake runs the queued follow-up turn");
        assert_eq!(outcome, crate::WakeOutcome::Ran);

        let events = captured.lock().unwrap().clone();
        let tool_end_idx = events
            .iter()
            .position(|e| matches!(e.announced(), Some(AgentEvent::ToolExecutionEnd { .. })))
            .expect("the wake turn's tool batch finished");
        let steer_end_idx = events
            .iter()
            .position(|e| {
                let text = e.stored_message().and_then(user_text);
                text.is_some_and(|t| t == "steer now")
            })
            .expect("steering injected during the wake turn");
        let second_inference_idx = events
            .iter()
            .enumerate()
            .filter(|(_, e)| matches!(e.announced(), Some(AgentEvent::MessageStart { .. })))
            .map(|(i, _)| i)
            .nth(1)
            .expect("the wake turn's second inference started");
        assert!(
            tool_end_idx < steer_end_idx && steer_end_idx < second_inference_idx,
            "steering must land after the wake turn's tool batch and before its \
             next inference (tool_end={tool_end_idx}, steer={steer_end_idx}, \
             inference={second_inference_idx})"
        );
        assert!(queues.waiting(AgentId::Main).is_empty());
    }

    // ===== Parallel tool execution =====

    use crate::tool::ExecutionMode;

    /// Build a finalized assistant message carrying several `tool_call`
    /// blocks, `stop_reason = ToolUse`. Each `(id, name, args)` becomes
    /// one block, so the parallel-execution tests can put a whole batch
    /// in one assistant message.
    fn finalize_tool_uses(calls: &[(&str, &str, serde_json::Value)]) -> AssistantMessage {
        AssistantMessage {
            content: calls
                .iter()
                .map(|(id, name, args)| {
                    AssistantContent::ToolCall(ToolCall {
                        is_raw: false,
                        id: id.to_string(),
                        name: name.to_string(),
                        arguments: args.clone(),
                    })
                })
                .collect(),
            api: SCRIPT_API.to_string(),
            provider: SCRIPT_PROVIDER.to_string(),
            model: SCRIPT_MODEL.to_string(),
            account: None,
            response_id: Some("test-multi-tool".to_string()),
            usage: Default::default(),
            stop_reason: StopReason::ToolUse,
            error: None,
            timestamp: 0,
        }
    }

    /// `tool_call_id`s of the transcript's `ToolResult` messages, in
    /// transcript order — which is the order the agent finalized them.
    fn tool_result_ids(agent: &Agent) -> Vec<String> {
        agent
            .messages()
            .iter()
            .filter_map(|m| match m.as_stored_wire() {
                Some(Message::ToolResult(r)) => Some(r.tool_call_id.clone()),
                _ => None,
            })
            .collect()
    }

    /// Shared observation state for [`ProbeTool`] instances.
    #[derive(Default)]
    struct ProbeState {
        /// Probe `execute` bodies currently in flight.
        active: Mutex<usize>,
        /// High-water mark of `active` — the real concurrency observed.
        max_active: Mutex<usize>,
        /// Call ids in the order their bodies ran to completion.
        finish_order: Mutex<Vec<String>>,
    }

    #[derive(serde::Deserialize, schemars::JsonSchema)]
    struct ProbeInput {
        id: String,
        #[serde(default)]
        delay_ms: u64,
    }

    /// Test tool that records concurrency and completion order against a
    /// shared [`ProbeState`], optionally sleeping so overlap is
    /// observable. Name and execution mode are per-instance so one test
    /// can register both a parallel and a serial variant over the same
    /// state.
    #[derive(Clone)]
    struct ProbeTool {
        name: &'static str,
        mode: ExecutionMode,
        state: Arc<ProbeState>,
        /// When set, the probe fires this token at the very start of
        /// `execute`, before it yields. Lets a test trigger
        /// cancellation deterministically from inside the tool batch
        /// (no wall-clock race): the agent's per-tool `select!` sees
        /// the cancel the next time the probe's body suspends.
        cancel_on_start: Option<CancellationToken>,
    }

    impl ToolDefinition for ProbeTool {
        type Input = ProbeInput;

        fn name(&self) -> &'static str {
            self.name
        }

        fn description(&self) -> &'static str {
            "concurrency probe"
        }

        fn execution_mode(&self) -> ExecutionMode {
            self.mode
        }

        async fn execute(
            &self,
            _ctx: &mut dyn ToolContext,
            input: ProbeInput,
        ) -> Result<ToolOutcome, crate::BoxError> {
            // Fire the cancel before any yield so the per-tool
            // `select!` observes it the moment this body suspends at
            // the sleep below, dropping the future before it can record
            // a completion.
            if let Some(token) = &self.cancel_on_start {
                token.cancel();
            }
            let now = {
                let mut active = self.state.active.lock().unwrap();
                *active += 1;
                *active
            };
            {
                let mut max = self.state.max_active.lock().unwrap();
                *max = (*max).max(now);
            }
            if input.delay_ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(input.delay_ms)).await;
            }
            self.state
                .finish_order
                .lock()
                .unwrap()
                .push(input.id.clone());
            *self.state.active.lock().unwrap() -= 1;
            Ok(ToolOutcome {
                structured_content: None,
                content: vec![aj_models::types::UserContent::text(input.id.clone())],
                details: ToolDetails::Text {
                    summary: input.id,
                    body: String::new(),
                },
                is_error: false,
            })
        }
    }

    #[derive(serde::Deserialize, schemars::JsonSchema)]
    struct HeldInput {
        id: String,
        #[serde(default)]
        hold: bool,
    }

    /// Test tool whose held call says that it started and then ends only
    /// when the test releases it. A call that is not held ends at once.
    #[derive(Clone, Default)]
    struct HeldTool {
        started: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }

    impl ToolDefinition for HeldTool {
        type Input = HeldInput;

        fn name(&self) -> &'static str {
            "held"
        }

        fn description(&self) -> &'static str {
            "a call the test holds"
        }

        async fn execute(
            &self,
            _ctx: &mut dyn ToolContext,
            input: HeldInput,
        ) -> Result<ToolOutcome, crate::BoxError> {
            if input.hold {
                self.started.notify_one();
                self.release.notified().await;
            }
            Ok(ToolOutcome {
                structured_content: None,
                content: vec![aj_models::types::UserContent::text(input.id.clone())],
                details: ToolDetails::Text {
                    summary: input.id,
                    body: String::new(),
                },
                is_error: false,
            })
        }
    }

    /// One response that calls `held` twice: `slow`, which the test
    /// holds, then `fast`.
    fn slow_then_fast() -> Vec<AssistantMessageEvent> {
        finalize_script(finalize_tool_uses(&[
            (
                "slow",
                "held",
                serde_json::json!({"id": "slow", "hold": true}),
            ),
            ("fast", "held", serde_json::json!({"id": "fast"})),
        ]))
    }

    /// Have `store` signal when the result of call `fast` is stored.
    fn when_fast_is_stored(store: &MemoryStore) -> Arc<tokio::sync::Notify> {
        let stored_fast = Arc::new(tokio::sync::Notify::new());
        store.watch({
            let stored_fast = Arc::clone(&stored_fast);
            move |stored| {
                if let Stored::Message { message, .. } = stored
                    && let Some(Message::ToolResult(result)) = message.as_stored_wire()
                    && result.tool_call_id == "fast"
                {
                    stored_fast.notify_one();
                }
            }
        });
        stored_fast
    }

    /// The tool results `store` holds, as `(call id, text, is_error)` in
    /// the order they were stored.
    fn stored_results(store: &MemoryStore) -> Vec<(String, String, bool)> {
        let results = store.tool_results().into_iter();
        results
            .map(|(_, result)| {
                let text = match result.content.first() {
                    Some(aj_models::types::UserContent::Text(text)) => text.text.clone(),
                    _ => String::new(),
                };
                (result.tool_call_id, text, result.is_error)
            })
            .collect()
    }

    /// A result is stored when its call finishes, whatever the calls
    /// made before it are doing. The stored order is the order in which
    /// the calls finished, and the next request carries the results in
    /// that order after the response that made the calls.
    ///
    /// The held call is released only once the other's result is seen
    /// in the store. An agent that kept that result back until the held
    /// call ended would never get there, and the timeout would end the
    /// test.
    #[tokio::test(start_paused = true)]
    async fn a_result_is_stored_when_its_call_finishes() {
        let held = HeldTool::default();
        let provider = Arc::new(ChildRecordingProvider {
            scripted: ScriptedProvider::from_event_vecs(vec![
                slow_then_fast(),
                finalize_script(finalize_text("done")),
            ])
            .on_exhausted(ExhaustedBehavior::Panic),
            calls: Mutex::new(Vec::new()),
        });
        let store = MemoryStore::default();
        let mut agent = build_agent_on(
            Arc::new(store.clone()),
            Vec::new(),
            vec![held.clone().into()],
        );
        agent.provider = Arc::<ChildRecordingProvider>::clone(&provider);
        let stored_fast = when_fast_is_stored(&store);

        let turn = agent.run_single_turn("go".to_string());
        let release = async {
            held.started.notified().await;
            stored_fast.notified().await;
            assert_eq!(
                stored_results(&store),
                vec![("fast".to_string(), "fast".to_string(), false)],
                "the fast call's result is stored while the slow call runs"
            );
            held.release.notify_one();
        };
        let (turn, ()) = tokio::time::timeout(std::time::Duration::from_secs(60), async {
            tokio::join!(turn, release)
        })
        .await
        .expect("the fast result is stored before the slow call ends");
        turn.expect("turn");

        assert_eq!(
            stored_results(&store),
            vec![
                ("fast".to_string(), "fast".to_string(), false),
                ("slow".to_string(), "slow".to_string(), false),
            ]
        );
        assert_eq!(tool_result_ids(&agent), vec!["fast", "slow"]);
        let calls = provider.calls.lock().unwrap();
        let request: Vec<String> = calls[1]
            .1
            .messages
            .iter()
            .map(|message| match message {
                Message::User(_) => "user".to_string(),
                Message::Assistant(_) => "assistant".to_string(),
                Message::ToolResult(result) => format!("result {}", result.tool_call_id),
            })
            .collect();
        assert_eq!(
            request,
            vec!["user", "assistant", "result fast", "result slow"]
        );
    }

    /// A cancel while one call of a group still runs leaves the result
    /// of the call that finished as it was stored and answers the
    /// running call as cancelled. Each call has one result.
    #[tokio::test(start_paused = true)]
    async fn a_cancel_keeps_the_result_of_a_call_that_finished() {
        let held = HeldTool::default();
        let store = MemoryStore::default();
        let mut agent = build_agent_on(
            Arc::new(store.clone()),
            vec![slow_then_fast()],
            vec![held.clone().into()],
        );
        let stored_fast = when_fast_is_stored(&store);

        let cancel = CancellationToken::new();
        let turn = agent.prompt("go".to_string(), cancel.clone());
        let stop = async {
            held.started.notified().await;
            stored_fast.notified().await;
            cancel.cancel();
        };
        let (turn, ()) = tokio::time::timeout(std::time::Duration::from_secs(60), async {
            tokio::join!(turn, stop)
        })
        .await
        .expect("the fast result is stored before the slow call ends");
        assert!(matches!(turn, Err(crate::TurnError::Aborted)));

        assert_eq!(
            stored_results(&store),
            vec![
                ("fast".to_string(), "fast".to_string(), false),
                (
                    "slow".to_string(),
                    "held: cancelled by user".to_string(),
                    true
                ),
            ]
        );
        assert_eq!(tool_result_ids(&agent), vec!["fast", "slow"]);
    }

    /// A result is stored while a later call of its group still runs. A
    /// host that dies then keeps it.
    #[tokio::test(start_paused = true)]
    async fn a_result_is_stored_before_its_group_ends() {
        let state = Arc::new(ProbeState::default());
        let probe = ProbeTool {
            name: "probe",
            mode: ExecutionMode::Parallel,
            state: Arc::clone(&state),
            cancel_on_start: None,
        };
        let scripts = vec![
            finalize_script(finalize_tool_uses(&[
                (
                    "c0",
                    "probe",
                    serde_json::json!({"id": "c0", "delay_ms": 0}),
                ),
                (
                    "c1",
                    "probe",
                    serde_json::json!({"id": "c1", "delay_ms": 60}),
                ),
            ])),
            finalize_script(finalize_text("done")),
        ];
        let store = MemoryStore::default();
        let mut agent = build_agent_on(Arc::new(store.clone()), scripts, vec![probe.into()]);
        // What had finished when each result was stored.
        let seen: Arc<Mutex<Vec<(String, Vec<String>)>>> = Arc::new(Mutex::new(Vec::new()));
        store.watch({
            let (seen, state) = (Arc::clone(&seen), Arc::clone(&state));
            move |stored| {
                if let Stored::Message { message, .. } = stored
                    && let Some(Message::ToolResult(result)) = message.as_stored_wire()
                {
                    let finished = state.finish_order.lock().unwrap().clone();
                    seen.lock()
                        .unwrap()
                        .push((result.tool_call_id.clone(), finished));
                }
            }
        });
        agent.run_single_turn("go".to_string()).await.expect("turn");

        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                ("c0".to_string(), vec!["c0".to_string()]),
                ("c1".to_string(), vec!["c0".to_string(), "c1".to_string()]),
            ]
        );
        assert_eq!(tool_result_ids(&agent), vec!["c0", "c1"]);
    }

    /// Serial tools are singleton barrier groups: two calls to a
    /// `Sequential` tool never overlap.
    #[tokio::test(start_paused = true)]
    async fn sequential_tools_never_overlap() {
        let state = Arc::new(ProbeState::default());
        let probe = ProbeTool {
            name: "seq",
            mode: ExecutionMode::Sequential,
            state: Arc::clone(&state),
            cancel_on_start: None,
        };
        let scripts = vec![
            finalize_script(finalize_tool_uses(&[
                ("c0", "seq", serde_json::json!({"id": "c0", "delay_ms": 20})),
                ("c1", "seq", serde_json::json!({"id": "c1", "delay_ms": 20})),
            ])),
            finalize_script(finalize_text("done")),
        ];
        let mut agent = build_agent(scripts, vec![probe.into()]);
        agent.run_single_turn("go".to_string()).await.expect("turn");

        assert_eq!(tool_result_ids(&agent), vec!["c0", "c1"]);
        assert_eq!(
            *state.max_active.lock().unwrap(),
            1,
            "serial tools must not overlap"
        );
        assert_eq!(
            *state.finish_order.lock().unwrap(),
            vec!["c0".to_string(), "c1".to_string()]
        );
    }

    /// The concurrency cap bounds in-flight calls within a parallel
    /// group, and every call gets its result.
    #[tokio::test(start_paused = true)]
    async fn concurrency_cap_bounds_in_flight_calls() {
        let state = Arc::new(ProbeState::default());
        let probe = ProbeTool {
            name: "probe",
            mode: ExecutionMode::Parallel,
            state: Arc::clone(&state),
            cancel_on_start: None,
        };
        let scripts = vec![
            finalize_script(finalize_tool_uses(&[
                (
                    "c0",
                    "probe",
                    serde_json::json!({"id": "c0", "delay_ms": 40}),
                ),
                (
                    "c1",
                    "probe",
                    serde_json::json!({"id": "c1", "delay_ms": 40}),
                ),
                (
                    "c2",
                    "probe",
                    serde_json::json!({"id": "c2", "delay_ms": 40}),
                ),
                (
                    "c3",
                    "probe",
                    serde_json::json!({"id": "c3", "delay_ms": 40}),
                ),
            ])),
            finalize_script(finalize_text("done")),
        ];
        let mut agent = build_agent(scripts, vec![probe.into()]);
        agent.max_tool_concurrency = 2;
        agent.run_single_turn("go".to_string()).await.expect("turn");

        assert_eq!(
            *state.max_active.lock().unwrap(),
            2,
            "a cap of 2 must bound concurrent probes to 2"
        );
        // The calls of a pair finish together, in no set order.
        let mut answered = tool_result_ids(&agent);
        answered.sort();
        assert_eq!(answered, vec!["c0", "c1", "c2", "c3"]);
    }

    /// Cancelling mid-batch synthesizes a `tool_result` for every
    /// call — the in-flight parallel group and the not-yet-started
    /// serial barrier after it — the group's before the barrier's, and
    /// the turn ends in `Aborted`. No `tool_use` is left dangling.
    ///
    /// The cancel is fired from inside the first probe's `execute`
    /// (via `cancel_on_start`) rather than a background timer, so the
    /// in-flight batch is provably cancelled while running, with no
    /// wall-clock race.
    #[tokio::test]
    async fn cancellation_synthesizes_results_for_whole_batch() {
        let state = Arc::new(ProbeState::default());
        let cancel = CancellationToken::new();
        // The first parallel probe cancels the turn the moment it
        // starts; both parallel calls then drop at their next suspend
        // point and the serial barrier behind them is drained as
        // cancelled.
        let par = ProbeTool {
            name: "probe",
            mode: ExecutionMode::Parallel,
            state: Arc::clone(&state),
            cancel_on_start: Some(cancel.clone()),
        };
        let seq = ProbeTool {
            name: "seq",
            mode: ExecutionMode::Sequential,
            state: Arc::clone(&state),
            cancel_on_start: None,
        };
        let scripts = vec![finalize_script(finalize_tool_uses(&[
            (
                "c0",
                "probe",
                serde_json::json!({"id": "c0", "delay_ms": 1000}),
            ),
            (
                "c1",
                "probe",
                serde_json::json!({"id": "c1", "delay_ms": 1000}),
            ),
            ("c2", "seq", serde_json::json!({"id": "c2", "delay_ms": 0})),
        ]))];
        let mut agent = build_agent(scripts, vec![par.into(), seq.into()]);

        let result = agent.prompt("go".to_string(), cancel).await;
        assert!(matches!(result, Err(crate::TurnError::Aborted)));
        // The two calls of the group are cancelled together, in no set
        // order.
        let mut answered = tool_result_ids(&agent);
        assert_eq!(answered.pop().as_deref(), Some("c2"));
        answered.sort();
        assert_eq!(answered, vec!["c0", "c1"]);
        assert!(
            state.finish_order.lock().unwrap().is_empty(),
            "no probe body should complete: the parallel calls are dropped \
             and the serial barrier is drained as cancelled"
        );
    }

    /// Two foreground (`Blocking`) `agent` calls in one batch each spawn
    /// and drive a child concurrently. Both children are retained and
    /// both tool results land.
    #[tokio::test]
    async fn parallel_blocking_agent_calls_both_run() {
        use crate::SubAgentRegistry;

        // Parent emits two `agent` calls; each child runs one text turn.
        // The two child scripts are identical, so it doesn't matter
        // which child pops which (the provider serves them under its
        // mutex in nondeterministic order under concurrency).
        let scripts = vec![
            finalize_script(finalize_tool_uses(&[
                ("tu-1", "agent", serde_json::json!({"task": "a"})),
                ("tu-2", "agent", serde_json::json!({"task": "b"})),
            ])),
            finalize_script(finalize_text("sub report")),
            finalize_script(finalize_text("sub report")),
            finalize_script(finalize_text("parent done")),
        ];
        let mut agent = build_agent(scripts, vec![SpawnTool::blocking().into()]);
        let registry = SubAgentRegistry::default();
        agent.set_sub_agent_registry(registry.clone());

        agent
            .run_single_turn("delegate".to_string())
            .await
            .expect("turn");

        assert_eq!(registry.ids(), vec![1, 2], "both spawns retained");
        let mut answered = tool_result_ids(&agent);
        answered.sort();
        assert_eq!(answered, vec!["tu-1", "tu-2"]);
    }

    /// Output source for a task with no driver behind it.
    struct NoOutput;

    impl crate::tool::TaskOutputSource for NoOutput {
        fn snapshot(&self) -> crate::tool::TaskRead {
            crate::tool::TaskRead::default()
        }
    }

    /// Tool that starts a background task and records both the
    /// identity it ran as and the owner the registry recorded for the
    /// task.
    #[derive(Clone)]
    struct StartTaskTool {
        observed: Arc<Mutex<Vec<(AgentId, AgentId)>>>,
    }

    impl ToolDefinition for StartTaskTool {
        type Input = PingInput;

        fn name(&self) -> &'static str {
            "start_task"
        }

        fn description(&self) -> &'static str {
            "Test tool that starts a background task"
        }

        async fn execute(
            &self,
            ctx: &mut dyn ToolContext,
            _input: PingInput,
        ) -> Result<ToolOutcome, crate::BoxError> {
            let caller = ctx.agent_id();
            let started = ctx.start_background_task(
                TaskKind::Bash {
                    command: "sleep 30".to_string(),
                },
                "sleep 30".to_string(),
                Arc::new(NoOutput),
            )?;
            let registry = ctx.task_registry();
            let owner = registry
                .summary(started.id)
                .expect("the task is registered synchronously")
                .owner;
            self.observed.lock().unwrap().push((caller, owner));
            // There is no driver to ever flip this entry, so retire it
            // here rather than leave the registry with a phantom
            // `Running` task.
            registry.set_status(started.id, TaskStatus::Exited(Some(0)));
            Ok(ToolOutcome {
                structured_content: None,
                content: vec![aj_models::types::UserContent::text("started".to_string())],
                details: ToolDetails::Text {
                    summary: "start_task".to_string(),
                    body: String::new(),
                },
                is_error: false,
            })
        }
    }

    /// The identity a tool call runs as is the identity its background
    /// tasks are owned by, all the way through the production
    /// [`ToolContext`]: a task a sub-agent starts is owned by that
    /// sub-agent, not by the agent that spawned it.
    #[tokio::test]
    async fn sub_agent_owns_the_task_it_starts() {
        let observed: Arc<Mutex<Vec<(AgentId, AgentId)>>> = Arc::new(Mutex::new(Vec::new()));
        let start_task = StartTaskTool {
            observed: Arc::clone(&observed),
        };
        // The parent delegates, the child starts a task, then both
        // wrap up. The child inherits the parent's catalog minus
        // `agent`, so `start_task` is available to it.
        let scripts = vec![
            finalize_script(finalize_tool_use("tu-1", "agent")),
            finalize_script(finalize_tool_use("tu-2", "start_task")),
            finalize_script(finalize_text("sub done")),
            finalize_script(finalize_text("parent done")),
        ];
        let mut agent = build_agent(
            scripts,
            vec![SpawnTool::blocking().into(), start_task.into()],
        );
        agent
            .run_single_turn("delegate".to_string())
            .await
            .expect("turn");

        assert_eq!(
            *observed.lock().unwrap(),
            vec![(AgentId::Sub(1), AgentId::Sub(1))],
            "the child's tool call must run as, and own its tasks as, Sub(1)"
        );
    }
}

#[cfg(test)]
mod grouping_tests {
    use super::{PendingToolCall, group_tool_calls};

    fn call(id: &str, name: &str) -> PendingToolCall {
        (id.to_string(), name.to_string(), serde_json::Value::Null)
    }

    /// Tool names per group, for compact assertions.
    fn names(groups: &[Vec<PendingToolCall>]) -> Vec<Vec<&str>> {
        groups
            .iter()
            .map(|g| g.iter().map(|c| c.1.as_str()).collect())
            .collect()
    }

    #[test]
    fn contiguous_parallel_runs_coalesce_and_serial_tools_are_barriers() {
        let calls = vec![
            call("0", "par"),
            call("1", "par"),
            call("2", "seq"),
            call("3", "par"),
        ];
        let groups = group_tool_calls(calls, |name| name == "par");
        assert_eq!(
            names(&groups),
            vec![vec!["par", "par"], vec!["seq"], vec!["par"]]
        );
    }

    #[test]
    fn all_parallel_is_one_group() {
        let calls = vec![call("0", "par"), call("1", "par"), call("2", "par")];
        let groups = group_tool_calls(calls, |_| true);
        assert_eq!(names(&groups), vec![vec!["par", "par", "par"]]);
    }

    #[test]
    fn all_serial_is_singletons() {
        let calls = vec![call("0", "a"), call("1", "b")];
        let groups = group_tool_calls(calls, |_| false);
        assert_eq!(names(&groups), vec![vec!["a"], vec!["b"]]);
    }

    #[test]
    fn unknown_tool_is_a_barrier() {
        let calls = vec![call("0", "par"), call("1", "unknown"), call("2", "par")];
        let groups = group_tool_calls(calls, |name| name == "par");
        assert_eq!(
            names(&groups),
            vec![vec!["par"], vec!["unknown"], vec!["par"]]
        );
    }

    #[test]
    fn empty_batch_is_no_groups() {
        let groups = group_tool_calls(Vec::new(), |_| true);
        assert!(groups.is_empty());
    }
}
