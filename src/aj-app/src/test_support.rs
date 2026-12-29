//! TUI-agnostic test builders shared with downstream crates' tests.
//!
//! Gated behind the `test-support` feature (not `#[cfg(test)]`) so
//! consuming crates can build the same scripted-provider and run-config
//! fixtures in their own tests. A crate's `cfg(test)` items are not
//! visible across crate boundaries, which is why this is a feature.
//!
//! Frontend-bound helpers (a `Terminal` stub, the interactive
//! `SessionWorld` builder) stay in the consuming binary.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use aj_agent::Agent;
use aj_agent::events::{AgentEvent, AgentId, AgentSettings, CompactionPhase, SubAgentConclusion};
use aj_agent::message::{TaskNotificationKind, TaskOutcome};
use aj_agent::queue::{PendingKind, QueueEdit};
use aj_agent::store::SessionStore;
use aj_agent::tool::{TaskId, TaskKind, TaskStatus};
use aj_conf::Config;
use aj_models::provider::Provider;
use aj_models::registry::ModelInfo;
use aj_models::scripted::{ExhaustedBehavior, ScriptedProvider};
use aj_models::streaming::{AssistantMessageEvent, AssistantMessageEventStream};
use aj_models::types::{
    AssistantContent, AssistantMessage, Context, Message, SimpleStreamOptions, StopReason,
    StreamOptions, TextContent, ToolCall, UserContent,
};
use aj_session::{Committed, EntryRef, Journal, LogEntryKind, ProjectSessions, SessionLog};
use aj_wire::QueueState;
use serde::Serialize;
use serde_json::Value;
use tokio::sync::Mutex as TokioMutex;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::chat::{ChatState, Entry, EntryId, EntryKind, NoticeLevel, SubAgentStatus, ToolStatus};
use crate::client::SessionClient;
use crate::footer::ContextUsage;
use crate::session::{AgentLifecycle, SessionCore, SessionEntry, SessionSpec};
use crate::session_setup::RunConfigSnapshot;

/// [`ModelInfo`] consistent with the identity [`ScriptedProvider`]
/// stamps on every emitted partial, so the agent sees a coherent
/// provider identity in tests.
pub fn scripted_model_info() -> ModelInfo {
    ModelInfo {
        custom_auth: None,
        provider_name: None,
        supports_tools: true,
        output: vec![aj_models::registry::InputModality::Text],
        id: "scripted".to_string(),
        name: "scripted".to_string(),
        family: None,
        api: "scripted".to_string(),
        provider: "scripted".to_string(),
        base_url: "scripted://internal".to_string(),
        reasoning: false,
        reasoning_options: Vec::new(),
        // Host delegation fixtures exercise inherited-context models.
        inherit_parent_context: true,
        supports_verbosity: false,
        default_verbosity: None,
        speed_modes: Vec::new(),
        default_speed: None,
        input: vec![aj_models::registry::InputModality::Text],
        cost: aj_models::registry::ModelCost::default(),
        context_window: 0,
        max_tokens: 0,
    }
}

/// Finalized text-only assistant reply for scripting one-turn
/// exchanges (no tool calls, `EndTurn`).
pub fn finalized_text_message(text: &str) -> AssistantMessage {
    AssistantMessage {
        content: vec![AssistantContent::Text(TextContent {
            text: text.to_string(),
            text_signature: None,
        })],
        api: "scripted".to_string(),
        provider: "scripted".to_string(),
        model: "scripted".to_string(),
        account: None,
        response_id: Some("test-msg".to_string()),
        usage: Default::default(),
        stop_reason: StopReason::Stop,
        error: None,
        timestamp: 0,
    }
}

/// [`finalized_text_message`] carrying a non-zero input-token `usage`,
/// so occupancy-driven triggers see a real context size.
pub fn finalized_text_message_with_usage(text: &str, input_tokens: u64) -> AssistantMessage {
    let mut m = finalized_text_message(text);
    m.usage.input = input_tokens;
    m
}

/// Run-config snapshot over a [`ScriptedProvider`] replaying
/// `messages`. `ExhaustedBehavior::Panic` makes any unscripted
/// extra inference fail loudly.
pub fn scripted_run_config(messages: Vec<AssistantMessage>) -> Arc<StdMutex<RunConfigSnapshot>> {
    Arc::new(StdMutex::new(snapshot(scripted(
        messages,
        0,
        Duration::ZERO,
    ))))
}

/// Like [`scripted_run_config`] but with a non-zero `context_window`,
/// for tests that exercise occupancy-driven triggers (threshold
/// compaction, silent overflow).
pub fn scripted_run_config_with_window(
    messages: Vec<AssistantMessage>,
    context_window: u64,
) -> Arc<StdMutex<RunConfigSnapshot>> {
    let mut run = snapshot(scripted(messages, 0, Duration::ZERO));
    Arc::make_mut(&mut run.main.model_info).context_window = context_window;
    run.oracle = run.main.clone();
    Arc::new(StdMutex::new(run))
}

/// A provider over a [`ScriptedProvider`] replaying `messages`, which panics
/// on an inference past the end of the script.
pub fn scripted(
    messages: Vec<AssistantMessage>,
    chunk_size: usize,
    chunk_delay: Duration,
) -> Arc<ScriptedProvider> {
    Arc::new(
        ScriptedProvider::from_messages(messages, chunk_size, chunk_delay)
            .on_exhausted(ExhaustedBehavior::Panic),
    )
}

/// A run config whose main agent and oracle both ask `provider`, as the
/// scripted model.
pub fn snapshot(provider: Arc<dyn Provider>) -> RunConfigSnapshot {
    let main = crate::session_setup::ModelConfig {
        provider,
        model_info: Arc::new(scripted_model_info()),
        stream_options: StreamOptions::default(),
        thinking: None,
        thinking_display: None,
        speed: None,
        model_key: ("scripted".to_string(), "scripted".to_string()),
    };
    RunConfigSnapshot {
        oracle: main.clone(),
        main,
        accounts: Default::default(),
        session_id: None,
        tasks_dir: None,
    }
}

/// The config a test host reads, with bash's spill files aimed inside `dir`.
///
/// A background task's spill is persisted by contract, so left at the ambient
/// temp directory it would outlive the test that started the task.
pub fn harness_config(dir: impl AsRef<std::path::Path>) -> Config {
    Config {
        spill_dir: Some(dir.as_ref().join("spill").to_string_lossy().into_owned()),
        ..Config::default()
    }
}

/// A message that calls `tool` and stops for its result.
pub fn calling(text: &str, call_id: &str, tool: &str, args: Value) -> AssistantMessage {
    let mut message = finalized_text_message(text);
    message.content.push(AssistantContent::ToolCall(ToolCall {
        is_raw: false,
        id: call_id.to_string(),
        name: tool.to_string(),
        arguments: args,
    }));
    message.stop_reason = StopReason::ToolUse;
    message
}

/// A turn that delegates to a blocking sub-agent, then answers. Parent and
/// child share the provider, so the scripts are consumed in run order.
pub fn sub_agent_turn() -> Vec<AssistantMessage> {
    vec![
        calling(
            "delegating that",
            "call-sub",
            "agent",
            serde_json::json!({"task": "look into it"}),
        ),
        finalized_text_message("the sub found nothing"),
        finalized_text_message("nothing to report"),
    ]
}

/// A request a [`HeldProvider`] handed to its test instead of answering it.
pub struct Inference {
    pub context: Context,
    /// The agent's correlation identity (historically also its cache key).
    pub cache_key: Option<String>,
    pub prompt_cache_key: Option<String>,
    /// What the agent that asked reads. It carries only what the test pushes.
    pub stream: AssistantMessageEventStream,
    /// The cancellation of the turn that asked.
    pub cancel: CancellationToken,
    source: Option<AssistantMessageEventStream>,
    _end: Option<EndsOnDrop>,
}

/// Ends a held stream when the test lets go of it, so a failed assertion
/// does not leave the stream's consumer waiting.
struct EndsOnDrop(AssistantMessageEventStream);

impl Drop for EndsOnDrop {
    fn drop(&mut self) {
        self.0.end();
    }
}

impl Inference {
    /// Complete a bus-silent request as a provider that observed cancellation
    /// does. Ordinary agent inference also has its own cancellation select.
    pub fn finish_cancelled(&self) {
        assert!(self.cancel.is_cancelled());
        let mut message = AssistantMessage::empty();
        message.stop_reason = StopReason::Aborted;
        for step in aj_models::scripted::script_from_message(message, 0, Duration::ZERO).steps {
            self.stream.push(step.event);
        }
        self.stream.end();
    }

    pub fn answer(&self, message: AssistantMessage) {
        assert!(
            !self.cancel.is_cancelled(),
            "answering a cancelled inference"
        );
        for step in aj_models::scripted::script_from_message(message, 0, Duration::ZERO).steps {
            self.stream.push(step.event);
        }
        self.stream.end();
    }

    /// The script's answer to this request, which the test forwards to
    /// [`Self::stream`] event by event or all at once.
    ///
    /// Panics unless the provider was built with [`HeldProvider::sourced`].
    pub fn source(&mut self) -> &mut AssistantMessageEventStream {
        self.source
            .as_mut()
            .expect("the provider gives its held inferences a script")
    }
}

type Holds = Box<dyn Fn(usize, &Context) -> bool + Send + Sync>;

/// A provider whose inferences stay open until the test answers them or the
/// host cancels them. Receiving a request proves cancellation is aimed at an
/// actual running turn.
///
/// Every inference is held unless [`Self::holding`] says which are. The agent
/// supplies simple stream options, so [`Provider::stream`] panics.
pub struct HeldProvider {
    requests: mpsc::UnboundedSender<Inference>,
    calls: AtomicUsize,
    panic_next: Arc<AtomicBool>,
    /// Whether the provider takes raw tool calls, which Code Mode needs.
    freeform: bool,
    started: bool,
    rest: Option<(Holds, Arc<ScriptedProvider>)>,
    source: Option<Arc<ScriptedProvider>>,
}

impl HeldProvider {
    /// A provider that holds every inference, and the channel each one
    /// arrives on.
    pub fn new() -> (Self, mpsc::UnboundedReceiver<Inference>) {
        let (requests, receiver) = mpsc::unbounded_channel();
        let provider = Self {
            requests,
            calls: AtomicUsize::new(0),
            panic_next: Arc::default(),
            freeform: false,
            started: false,
            rest: None,
            source: None,
        };
        (provider, receiver)
    }

    /// Take raw tool calls, which Code Mode needs.
    pub fn freeform(mut self) -> Self {
        self.freeform = true;
        self
    }

    /// Push the stream's `Start` event before handing an inference to the
    /// test, so the agent has a message under way while it is held.
    pub fn started(mut self) -> Self {
        self.started = true;
        self
    }

    /// Hold only the inferences `holds` picks, by the provider's call index
    /// from zero and the request's context. `rest` answers the others.
    pub fn holding(
        mut self,
        holds: impl Fn(usize, &Context) -> bool + Send + Sync + 'static,
        rest: Arc<ScriptedProvider>,
    ) -> Self {
        self.rest = Some((Box::new(holds), rest));
        self
    }

    /// Give each held inference `script`'s answer to it as
    /// [`Inference::source`], taken from the script when the request arrives.
    /// Such an inference ends its stream when the test drops it, so a failed
    /// assertion does not leave the stream's consumer waiting.
    pub fn sourced(mut self, script: Arc<ScriptedProvider>) -> Self {
        self.source = Some(script);
        self
    }

    /// A switch that makes the next inference panic in the provider. The
    /// panic clears it.
    pub fn panic_next(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.panic_next)
    }
}

impl Provider for HeldProvider {
    fn supports_freeform_tools(&self) -> bool {
        self.freeform
    }

    fn stream(&self, _: &ModelInfo, _: &Context, _: &StreamOptions) -> AssistantMessageEventStream {
        panic!("the agent supplies simple stream options");
    }

    fn stream_simple(
        &self,
        model: &ModelInfo,
        context: &Context,
        options: &SimpleStreamOptions,
    ) -> AssistantMessageEventStream {
        assert!(
            !self.panic_next.swap(false, Ordering::SeqCst),
            "injected provider panic"
        );
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some((holds, rest)) = &self.rest
            && !holds(call, context)
        {
            return rest.stream_simple(model, context, options);
        }
        let stream = AssistantMessageEventStream::new();
        if self.started {
            stream.push(AssistantMessageEvent::Start {
                partial: finalized_text_message(""),
            });
        }
        let source = self
            .source
            .as_ref()
            .map(|script| script.stream_simple(model, context, options));
        assert!(
            self.requests
                .send(Inference {
                    context: context.clone(),
                    cache_key: options.base.session_id.clone(),
                    prompt_cache_key: options.base.effective_prompt_cache_key().map(str::to_owned),
                    stream: stream.clone(),
                    cancel: options.base.cancel.clone().expect("turn cancellation"),
                    _end: source.is_some().then(|| EndsOnDrop(stream.clone())),
                    source,
                })
                .is_ok()
        );
        stream
    }
}

/// A provider that keeps the context of every request it passes on to the
/// one it wraps, in the order they were asked.
///
/// It reports the default tool capabilities, not the wrapped provider's.
pub struct Recording {
    inner: Arc<dyn Provider>,
    pub contexts: Arc<StdMutex<Vec<Context>>>,
}

impl Recording {
    pub fn new(inner: Arc<dyn Provider>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            contexts: Arc::default(),
        })
    }
}

impl Provider for Recording {
    fn stream(
        &self,
        model: &ModelInfo,
        context: &Context,
        options: &StreamOptions,
    ) -> AssistantMessageEventStream {
        self.contexts.lock().unwrap().push(context.clone());
        self.inner.stream(model, context, options)
    }

    fn stream_simple(
        &self,
        model: &ModelInfo,
        context: &Context,
        options: &SimpleStreamOptions,
    ) -> AssistantMessageEventStream {
        self.contexts.lock().unwrap().push(context.clone());
        self.inner.stream_simple(model, context, options)
    }
}

/// Wrap the main agent's provider in `run` in a [`Recording`] and return
/// the contexts it keeps.
pub fn record_main_requests(run: &StdMutex<RunConfigSnapshot>) -> Arc<StdMutex<Vec<Context>>> {
    let mut run = run.lock().unwrap();
    let recording = Recording::new(Arc::clone(&run.main.provider));
    let contexts = Arc::clone(&recording.contexts);
    run.main.provider = recording;
    contexts
}

/// The open stream of an inference [`HoldFirst`] held, and the cancellation
/// of the turn that asked.
pub type HeldStream = (AssistantMessageEventStream, CancellationToken);

/// Hands the first inference to the test, which answers it with a message of
/// its own, and passes every other one to `provider`. The held request's
/// context is recorded with the rest, and it takes nothing from the script
/// behind `provider`.
///
/// With a `task`, the inference held is the first whose context has a user
/// message with exactly that text, which picks out the sub-agent given it.
/// The agent supplies simple stream options, so [`Provider::stream`] panics.
pub struct HoldFirst {
    pub provider: Arc<Recording>,
    pub ready: StdMutex<Option<oneshot::Sender<HeldStream>>>,
    pub task: Option<&'static str>,
}

impl Provider for HoldFirst {
    fn stream(&self, _: &ModelInfo, _: &Context, _: &StreamOptions) -> AssistantMessageEventStream {
        panic!("the agent supplies simple stream options");
    }

    fn stream_simple(
        &self,
        model: &ModelInfo,
        context: &Context,
        options: &SimpleStreamOptions,
    ) -> AssistantMessageEventStream {
        let matches_task = self.task.is_none_or(|task| {
            context.messages.iter().any(|message| {
                matches!(message, Message::User(user)
                if user.content.iter().any(|content| {
                    matches!(content, UserContent::Text(text) if text.text == task)
                }))
            })
        });
        let ready = matches_task
            .then(|| self.ready.lock().unwrap().take())
            .flatten();
        if let Some(ready) = ready {
            self.provider.contexts.lock().unwrap().push(context.clone());
            let stream = AssistantMessageEventStream::new();
            assert!(
                ready
                    .send((
                        stream.clone(),
                        options.base.cancel.clone().expect("turn cancellation")
                    ))
                    .is_ok()
            );
            stream
        } else {
            self.provider.stream_simple(model, context, options)
        }
    }
}

/// Give the main agent a prompt the way a host gives one to a busy agent:
/// as pending input in the session's store, which a turn started with
/// [`crate::turn::TurnStart::Wake`] takes.
pub async fn queue_prompt(journal: &Journal, text: &str) {
    queue_input(
        journal,
        AgentId::Main,
        QueueEdit::FollowUp(&[UserContent::text(text)]),
    )
    .await;
}

/// Change `agent`'s pending input in the session's store, as a host does
/// for a command, and publish nothing.
pub async fn queue_input(journal: &Journal, agent: AgentId, edit: QueueEdit<'_>) -> Option<String> {
    let edited = journal.edit_input(agent, edit).await;
    edited.expect("the store takes the edit")
}

/// Queue `text` for `agent` as a follow-up, as [`queue_input`] does.
pub async fn queue_follow_up(journal: &Journal, agent: AgentId, text: &str) {
    queue_input(
        journal,
        agent,
        QueueEdit::FollowUp(&[UserContent::text(text)]),
    )
    .await;
}

/// `agent`'s pending input as the user messages it becomes, steering and
/// follow-up.
pub fn queued_messages(
    journal: &Journal,
    agent: AgentId,
) -> (
    Vec<aj_agent::message::AgentMessage>,
    Vec<aj_agent::message::AgentMessage>,
) {
    SessionStore::waiting(journal, agent).queued()
}

/// How many steering and follow-up messages wait in the session, for all
/// its agents.
pub fn queued_counts(journal: &Journal) -> (usize, usize) {
    let waiting = journal.all_waiting().into_iter();
    waiting.fold((0, 0), |(steering, follow_up), (_, waiting)| {
        let (more_steering, more_follow_up) = waiting.queued();
        (
            steering + more_steering.len(),
            follow_up + more_follow_up.len(),
        )
    })
}

/// The kind of `agent`'s pending input, as the session's store holds it.
pub fn queued_kind(journal: &Journal, agent: AgentId) -> Option<PendingKind> {
    let input = SessionStore::waiting(journal, agent).input();
    input.map(|(kind, _)| kind)
}

/// The text of `agent`'s pending input, as the session's store holds it.
/// Empty when nothing is pending.
pub fn queued_text(journal: &Journal, agent: AgentId) -> String {
    let input = SessionStore::waiting(journal, agent).input();
    input.map(|(_, input)| input.text()).unwrap_or_default()
}

/// How many task notifications wait for `agent`, as the session's store
/// holds them.
pub fn waiting_notices(journal: &Journal, agent: AgentId) -> usize {
    SessionStore::waiting(journal, agent).notifications()
}

/// Build a headless agent over a fresh (`Create`) session by running
/// the frontend-agnostic session setup through [`SessionCore::build`],
/// then decomposing the core into the owned agent, its shared log and
/// its journal. This keeps the seeding sequence in one place: the same
/// path a live interactive session takes. The agent commits every turn it
/// is driven through to the log.
pub fn build_test_agent(
    persistence: &ProjectSessions,
    run_config: &Arc<StdMutex<RunConfigSnapshot>>,
) -> (Agent, Arc<TokioMutex<SessionLog>>, Journal) {
    let config = Config::default();
    let spec = SessionSpec::Create {
        entry: SessionEntry::Startup,
        session_env: None,
    };
    // The core owns its own run config (one per session), so the shared
    // fixture is cloned in rather than handed over. Tests that stage a
    // change through `run_config` after this therefore need
    // `core.run_config`, not the fixture.
    let snapshot = run_config
        .lock()
        .expect("run config mutex poisoned")
        .clone();
    let (core, _seed) = SessionCore::build(&config, snapshot, persistence, &spec, None)
        .expect("build session core");
    core.into_test_agent()
}

/// [`build_test_agent`] with the journal's stream: every entry the agent
/// stores and everything it announces beside arrives on the returned
/// receiver, which is what a session host fans out to its clients.
pub fn build_tagged_test_agent(
    persistence: &ProjectSessions,
    run_config: &Arc<StdMutex<RunConfigSnapshot>>,
) -> (
    Agent,
    Arc<TokioMutex<SessionLog>>,
    Journal,
    UnboundedReceiver<Committed>,
) {
    let (agent, log, journal) = build_test_agent(persistence, run_config);
    let rx = journal.stream();
    (agent, log, journal, rx)
}

/// The session every frame of this fixture layer belongs to.
pub const FIXTURE_SESSION: &str = "fixture-session";

/// The epoch the fixture layer's host serves under.
pub const FIXTURE_EPOCH: &str = "fixture-epoch";

/// What a host says of a session besides its entries: the state no entry
/// carries.
#[derive(Clone, Debug, Default)]
pub struct HostState {
    /// Whether the main agent takes a turn.
    pub working: bool,
    pub turn_interrupted: bool,
    /// The sub-agents the host runs.
    pub sub_agents: aj_wire::LiveSubAgents,
    /// The notice of a session that is not stored yet. A fixture that
    /// holds the session's log says what the log's draft says.
    pub draft_context: Option<String>,
    pub tasks: aj_wire::TaskTable,
    pub queues: QueueState,
}

/// The frames of the attach block a host serves a client of `session`
/// that offers the position `after`: the opening `state`, the entries a
/// read of the store returns for that position, and `caught_up`.
pub fn attach_frames(
    session: &str,
    epoch: &str,
    read: &aj_session::ThreadRead,
    after: Option<u64>,
    settings: AgentSettings,
    host: &HostState,
) -> Vec<aj_wire::Frame> {
    let block = read.block(after).expect("read the block");
    block_frames(session, epoch, block, settings, host)
}

/// The frames of an attach block that gives a client `block` (see
/// [`attach_frames`]).
fn block_frames(
    session: &str,
    epoch: &str,
    block: aj_session::ClientBlock,
    settings: AgentSettings,
    host: &HostState,
) -> Vec<aj_wire::Frame> {
    let mut frames = vec![state_frame(session, epoch, true, settings, host)];
    if block.start.is_some() || !block.entries.entries.is_empty() {
        frames.push(aj_wire::Frame::Entries {
            thread: None,
            session: session.to_string(),
            epoch: epoch.to_string(),
            start: block.start,
            entries: block.entries.sent(),
        });
    }
    frames.push(aj_wire::Frame::CaughtUp {
        thread: None,
        session: session.to_string(),
        epoch: epoch.to_string(),
        last_seq: block.last_seq,
        tasks: host.tasks.clone(),
        queues: host.queues.clone(),
    });
    frames
}

/// The `state` frame of a host that says `host`: the one that opens an
/// attach block, or the one it publishes when what it says changed.
pub fn state_frame(
    session: &str,
    epoch: &str,
    opens_block: bool,
    settings: AgentSettings,
    host: &HostState,
) -> aj_wire::Frame {
    aj_wire::Frame::State {
        thread: None,
        turn_interrupted: host.turn_interrupted,
        session: session.to_string(),
        epoch: epoch.to_string(),
        opens_block,
        working: host.working,
        settings,
        oracle_settings: None,
        goal: None,
        turn_outcome: None,
        credential_warning: None,
        sub_agents: host.sub_agents.clone(),
        task_notifications: Vec::new(),
        draft_context: host.draft_context.clone(),
    }
}

/// Frame one item for the single-thread fixture stream. Branch-addressed
/// delivery is exercised through SessionHost rather than this adapter.
pub fn stream_frame(session: &str, epoch: &str, item: Committed) -> aj_wire::Frame {
    match item {
        Committed::Entries(entries, _) => aj_wire::Frame::Entries {
            thread: None,
            session: session.to_string(),
            epoch: epoch.to_string(),
            start: None,
            entries: entries.sent(),
        },
        Committed::Event { event } | Committed::ThreadEvent { event, .. } => {
            aj_wire::Frame::Event {
                thread: None,
                session: session.to_string(),
                epoch: epoch.to_string(),
                event: event.into(),
            }
        }
    }
}

/// One client of the fixture session and the model it shows the session
/// in: a real [`SessionClient`] that is given what a host sends. It
/// decides nothing of what is shown.
pub struct View {
    pub client: SessionClient,
    pub chat: ChatState,
}

impl View {
    /// A client that has attached nothing, with a model for `settings`.
    pub fn new(settings: AgentSettings) -> Self {
        Self {
            client: SessionClient::new(FIXTURE_SESSION.to_string()),
            chat: ChatState::new(settings),
        }
    }

    /// A client that attached before the session held an entry and was
    /// then given `items` of the journal's stream as they were published.
    pub fn watching(items: impl IntoIterator<Item = Committed>) -> Self {
        let mut view = Self::new(fixture_settings());
        // What a read returns of a session the store does not hold yet:
        // a block that starts afresh and carries no entry.
        let empty = aj_session::ClientBlock {
            start: Some(aj_session::ViewStart {
                from: 1,
                usage: Default::default(),
                sub_usage: Default::default(),
                shown_from: 1,
            }),
            entries: Default::default(),
            last_seq: 0,
        };
        let (settings, host) = (view.settings(), HostState::default());
        for frame in block_frames(FIXTURE_SESSION, FIXTURE_EPOCH, empty, settings, &host) {
            let _ = view.apply(frame);
        }
        for item in items {
            view.stream(item);
        }
        view
    }

    /// A client that attaches to `log` now, to a host that runs nothing.
    pub fn attaching(log: &SessionLog) -> Self {
        let mut view = Self::new(fixture_settings());
        let host = HostState {
            draft_context: log.draft_context(),
            ..HostState::default()
        };
        view.attach(&log.client_read(), FIXTURE_EPOCH, &host);
        view
    }

    pub fn apply(&mut self, frame: aj_wire::Frame) -> crate::chat::Redraw {
        self.client.apply(&mut self.chat, frame)
    }

    /// Apply the attach block a host serves under `epoch` for the cursor
    /// this client offers. A cursor from another epoch says nothing about
    /// this one, so the block then starts afresh.
    pub fn attach(&mut self, read: &aj_session::ThreadRead, epoch: &str, host: &HostState) {
        let cursor = self.client.cursor().filter(|cursor| cursor.epoch == epoch);
        let after = cursor.map(|cursor| cursor.seq);
        let settings = self.settings();
        for frame in attach_frames(FIXTURE_SESSION, epoch, read, after, settings, host) {
            let _ = self.apply(frame);
        }
    }

    /// Apply the `state` frame a host under `epoch` publishes when what
    /// it says of the session changes to `host`. A journal's stream holds
    /// no such frame: the host's driver publishes it beside the stream.
    pub fn host_says(&mut self, epoch: &str, host: &HostState) {
        let frame = state_frame(FIXTURE_SESSION, epoch, false, self.settings(), host);
        let _ = self.apply(frame);
    }

    /// Apply one item of a journal's stream as the host publishes it.
    pub fn stream(&mut self, item: Committed) {
        let _ = self.apply(stream_frame(FIXTURE_SESSION, FIXTURE_EPOCH, item));
    }

    /// The main agent's settings as the model holds them, which is what
    /// the host's `state` says of a session whose settings did not change.
    fn settings(&self) -> AgentSettings {
        let settings = self.chat.footers().settings(AgentId::Main);
        settings.cloned().expect("a model has its main settings")
    }

    /// The rows of `agent`'s transcript.
    pub fn rows(&self, agent: AgentId) -> &[Entry] {
        let transcript = self.chat.transcript(agent);
        transcript.map(|t| t.entries()).unwrap_or_default()
    }

    pub fn canonical(&self) -> CanonicalState {
        CanonicalState::of(&self.chat, &self.client)
    }
}

/// The settings of a model the fixture layer makes.
fn fixture_settings() -> AgentSettings {
    AgentSettings {
        context_window: 0,
        provider: "scripted".into(),
        model_id: "scripted".into(),
        thinking: "off".into(),
        thinking_display: "default".into(),
        speed: "standard".into(),
        verbosity: "default".into(),
    }
}

/// One thing a host sends a client that watches: an entry it stored for
/// an agent, or an event it announces beside its entries.
#[derive(Clone, Debug)]
pub enum Sent {
    Entry(AgentId, LogEntryKind),
    Event(AgentEvent),
}

impl From<AgentEvent> for Sent {
    fn from(event: AgentEvent) -> Self {
        Sent::Event(event)
    }
}

impl Sent {
    /// The entry of `message`, stored for `agent`.
    pub fn message(agent: AgentId, message: aj_agent::message::AgentMessage) -> Self {
        Sent::Entry(agent, LogEntryKind::Message { message })
    }

    /// The entry of `agent`'s response `response`.
    pub fn response(agent: AgentId, response: AssistantMessage) -> Self {
        let message = aj_models::types::Message::Assistant(response);
        Self::message(agent, aj_agent::message::AgentMessage::wire(message))
    }

    /// The entry of a completed response of `agent` that makes `calls`
    /// and says nothing: each call's id, tool and arguments.
    pub fn calls(agent: AgentId, calls: &[(&str, &str, Value)]) -> Self {
        let calls = calls.iter().map(|(id, tool, arguments)| {
            AssistantContent::ToolCall(aj_models::types::ToolCall {
                is_raw: false,
                id: id.to_string(),
                name: tool.to_string(),
                arguments: arguments.clone(),
            })
        });
        let mut response = finalized_text_message("");
        response.content = calls.collect();
        response.stop_reason = StopReason::ToolUse;
        Self::response(agent, response)
    }

    /// The entry of the result of `agent`'s tool call `call_id`, with its
    /// details stored as an agent stores them.
    pub fn tool_result(
        agent: AgentId,
        call_id: &str,
        tool: &str,
        details: &aj_agent::tool::ToolDetails,
        content: Vec<UserContent>,
        is_error: bool,
    ) -> Self {
        let result = aj_models::types::ToolResultMessage {
            content,
            details: Some(serde_json::to_value(details).expect("details serialize")),
            ..aj_models::types::ToolResultMessage::text(call_id, tool, "", is_error)
        };
        let message = aj_models::types::Message::ToolResult(result);
        Self::message(agent, aj_agent::message::AgentMessage::wire(message))
    }

    /// The entry that starts the run of the sub-agent `child` for the
    /// tool call `call_id` of the main agent.
    pub fn spawn(child: AgentId, call_id: &str, start: SpawnOf) -> Self {
        let spawn = LogEntryKind::SubAgentSpawn {
            inherit_context: false,
            task: start.task,
            tool_name: start.tool_name,
            call_id: Some(call_id.to_string()),
            background: start.background,
            settings: start.settings,
        };
        assert!(matches!(child, AgentId::Sub(_)), "a run is a sub-agent's");
        Sent::Entry(child, spawn)
    }

    /// The entry that ends the run of the sub-agent `child`.
    pub fn run_end(child: AgentId, report: &str, conclusion: SubAgentConclusion) -> Self {
        assert!(matches!(child, AgentId::Sub(_)), "a run is a sub-agent's");
        let report = report.to_string();
        Sent::Entry(child, LogEntryKind::SubAgentEnd { conclusion, report })
    }
}

/// What a spawn entry records of a run besides its call.
#[derive(Clone, Debug)]
pub struct SpawnOf {
    pub task: String,
    pub tool_name: String,
    pub background: bool,
    pub settings: AgentSettings,
}

/// What an agent stores when the main agent delegates to the sub-agent
/// `child`: its response that makes the one call of `start`'s tool, and
/// the spawn entry of the run for that call. Returns the call's id with
/// the two entries, in order.
///
/// Use a repeatable response ID so equivalent transcripts compare equal.
pub fn delegation(child: AgentId, start: SpawnOf) -> (String, [Sent; 2]) {
    let AgentId::Sub(n) = child else {
        panic!("a run is a sub-agent's");
    };
    let call = format!("spawn-{n}");
    let arguments = serde_json::json!({"task": start.task});
    // A spawn entry that names no tool is of an `agent` call.
    let called = match start.tool_name.as_str() {
        "" => "agent",
        named => named,
    };
    let delegating = Sent::calls(AgentId::Main, &[(&call, called, arguments)]);
    let Sent::Entry(_, LogEntryKind::Message { mut message }) = delegating else {
        unreachable!("a response is a message");
    };
    message.set_id(format!("01000000-0000-7000-8000-{n:012x}"));
    let delegating = Sent::message(AgentId::Main, message);
    let spawn = Sent::spawn(child, &call, start);
    (call, [delegating, spawn])
}

/// Store `entry` for `agent` in `log` where an agent stores it: at the
/// end of the agent's thread, or, for a sub-agent with no run on the
/// thread, as the start of its run at the main agent's head.
pub fn store_as_agent(
    log: &mut SessionLog,
    agent: AgentId,
    entry: LogEntryKind,
) -> Result<EntryRef, aj_session::SessionError> {
    match agent {
        AgentId::Sub(n) if log.latest_leaf(agent).is_none() => {
            let head = log.head().cloned();
            let at = head.expect("a run starts at an entry of the main agent");
            log.start_run(n, at, entry)
        }
        _ => log.append(agent, entry),
    }
}

/// A session a test writes as an agent does, with the commits a host
/// sends of it.
struct Written {
    log: SessionLog,
    /// Position of the last entry a commit carried.
    sent: u64,
    /// Where the session is stored. Dropped after the log that writes it.
    _dir: ScratchDir,
}

impl Default for Written {
    fn default() -> Self {
        let dir = ScratchDir::new();
        let persistence = aj_session::ProjectSessions::new(dir.0.clone());
        let log = SessionLog::create(&persistence).expect("create the session");
        Self {
            log,
            sent: 0,
            _dir: dir,
        }
    }
}

/// Stops the background commands the store still records when the test
/// ends, however it ends, a panic included. A task record outlives its host
/// by design, so nothing else would. Hold it so that it is dropped before
/// the store's directory is removed: it reads the store to find them.
pub struct RecordedTasks(pub ProjectSessions);

impl Drop for RecordedTasks {
    fn drop(&mut self) {
        for pid in self.0.recorded_task_pids() {
            drop(aj_tools::testing::Reaper(pid));
        }
    }
}

/// A directory of its own for one fixture's session, removed when the
/// fixture drops. Made with `std` alone: this module is compiled into the
/// crate under a feature, and the crate takes no dependency for it.
struct ScratchDir(std::path::PathBuf);

impl ScratchDir {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // The process id and a counter name a directory no other fixture
        // of this run or of a concurrent one has. `create_dir` refuses a
        // name that exists, so a stale one from a crashed run is not
        // shared either.
        let name = format!("aj-fixture-session-{}-{n}", std::process::id());
        let path = std::env::temp_dir().join(name);
        std::fs::create_dir(&path).expect("create the fixture's scratch directory");
        Self(path)
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl Written {
    fn write(&mut self, agent: AgentId, entry: LogEntryKind) -> EntryRef {
        let stored = store_as_agent(&mut self.log, agent, entry);
        stored.expect("the session takes the entry")
    }

    /// The commit of the entries after the last one sent, read from the
    /// store as a host reads the entries after a position, for a client
    /// of `session` under `epoch`. A draft's entries are not stored, so
    /// they are in no commit until the write that creates the session.
    fn commit(&mut self, session: &str, epoch: &str) -> Option<aj_wire::Frame> {
        let block = self.log.client_read().block(Some(self.sent));
        let block = block.expect("read the commit");
        if block.start.is_some() || block.entries.entries.is_empty() {
            return None;
        }
        self.sent = block.last_seq;
        Some(aj_wire::Frame::Entries {
            thread: None,
            session: session.to_string(),
            epoch: epoch.to_string(),
            start: None,
            entries: block.entries.sent(),
        })
    }
}

/// The commits a host of `session` under `epoch` sends a client that
/// watches while an agent stores `entries`, in order, in a session that
/// held nothing: for a test whose client is attached to a host the test
/// plays itself, frame by frame.
pub fn commit_frames(session: &str, epoch: &str, entries: Vec<Sent>) -> Vec<aj_wire::Frame> {
    let mut written = Written::default();
    let mut frames = Vec::new();
    for sent in entries {
        let Sent::Entry(agent, entry) = sent else {
            panic!("an event is not stored");
        };
        written.write(agent, entry);
        frames.extend(written.commit(session, epoch));
    }
    frames
}

/// A session a test writes as a host does, and one client that watches
/// it: every entry the test stores goes to a real [`SessionLog`] and
/// reaches a real [`SessionClient`] as the commit a read of the store
/// returns, and every event as the frame a host publishes. The model the
/// client shows the session in stays with the test, as it stays with a
/// frontend.
///
/// The client attaches when it is first given something: to the session
/// as the store holds it then. That is the empty session, so the client
/// watches from the first entry on, unless the test stored entries
/// before ([`Self::store_unseen`]), which makes it a client that attaches
/// late.
///
/// This decides nothing a client decides: which runs go on, what an
/// entry shows and when the model starts afresh are the client's. It
/// decides two things a host does. A sub-agent with no run on the thread
/// starts its run at the main agent's head, which is where an agent
/// spawns one. And it says which agents run and whether the session is a
/// draft as a host does, in a `state` frame whenever that changes (see
/// [`Self::note`]).
pub struct Watcher {
    session: Written,
    client: SessionClient,
    /// The epoch the host serves under.
    epoch: String,
    /// What the host says of the session now.
    host: HostState,
}

impl Default for Watcher {
    fn default() -> Self {
        Self {
            session: Written::default(),
            client: SessionClient::new(FIXTURE_SESSION.to_string()),
            epoch: FIXTURE_EPOCH.to_string(),
            host: HostState::default(),
        }
    }
}

impl Watcher {
    /// Store `entry` for `agent` and send the client the commit.
    pub fn store(&mut self, chat: &mut ChatState, agent: AgentId, entry: LogEntryKind) -> EntryRef {
        self.attached(chat);
        let sent = Sent::Entry(agent, entry.clone());
        let stored = self.session.write(agent, entry);
        // A host says what a commit changed before it sends the commit.
        self.note(chat, &sent);
        let _ = self.commit(chat);
        stored
    }

    /// Say which agents run after `sent`, and what the session's draft
    /// shows, as a host does: in a `state` frame, when it changed.
    ///
    /// A host reads this from the turns it drives and the turn state its
    /// store holds. Here it follows what the test gives. The main agent
    /// works between its `AgentStart` and its `AgentEnd`. A sub-agent runs
    /// from its spawn entry or its `AgentStart` to its end entry or its
    /// `AgentEnd`. It is assigned from a foreground spawn to its end
    /// entry, and as its `AgentStart` and `AgentEnd` say.
    fn note(&mut self, chat: &mut ChatState, sent: &Sent) {
        let said = |host: &HostState| {
            let subs = host.sub_agents.clone();
            (host.working, subs, host.draft_context.clone())
        };
        let before = said(&self.host);
        self.host.draft_context = self.session.log.draft_context();
        let host = &mut self.host;
        let set = |list: &mut Vec<usize>, n: usize, present: bool| {
            list.retain(|held| *held != n);
            if present {
                list.push(n);
                list.sort_unstable();
            }
        };
        match sent {
            Sent::Entry(AgentId::Sub(n), LogEntryKind::SubAgentSpawn { background, .. }) => {
                set(&mut host.sub_agents.running, *n, true);
                set(&mut host.sub_agents.assigned, *n, !background);
            }
            Sent::Entry(AgentId::Sub(n), LogEntryKind::SubAgentEnd { .. }) => {
                set(&mut host.sub_agents.running, *n, false);
                set(&mut host.sub_agents.assigned, *n, false);
            }
            Sent::Event(AgentEvent::AgentStart {
                agent_id,
                assignment_pending,
            }) => match agent_id {
                AgentId::Main => host.working = true,
                AgentId::Sub(n) => {
                    set(&mut host.sub_agents.running, *n, true);
                    set(&mut host.sub_agents.assigned, *n, *assignment_pending);
                }
            },
            Sent::Event(AgentEvent::AgentEnd {
                agent_id,
                assignment_pending,
                ..
            }) => match agent_id {
                AgentId::Main => host.working = false,
                AgentId::Sub(n) => {
                    set(&mut host.sub_agents.running, *n, false);
                    set(&mut host.sub_agents.assigned, *n, *assignment_pending);
                }
            },
            _ => {}
        }
        if said(&self.host) != before {
            self.say(chat);
        }
    }

    /// Send the client the `state` frame of what the host says now.
    fn say(&mut self, chat: &mut ChatState) {
        let settings = chat.footers().settings(AgentId::Main);
        let settings = settings.cloned().expect("a model has its main settings");
        let frame = state_frame(FIXTURE_SESSION, &self.epoch, false, settings, &self.host);
        let _ = self.client.apply(chat, frame);
    }

    /// The host says `host` from now on, and the client is sent the
    /// `state` frame that says so.
    pub fn host_says(&mut self, chat: &mut ChatState, host: HostState) {
        self.attached(chat);
        self.host = host;
        self.host.draft_context = self.session.log.draft_context();
        self.say(chat);
    }

    /// The client raises `event` itself, as a frontend does for what its
    /// own gesture earned: the confirmation in a command's answer.
    pub fn raise(&mut self, chat: &mut ChatState, event: AgentEvent) {
        let _ = self.client.apply_local(chat, event);
    }

    /// Store `message` for `agent` (see [`Self::store`]).
    pub fn message(
        &mut self,
        chat: &mut ChatState,
        agent: AgentId,
        message: aj_agent::message::AgentMessage,
    ) -> EntryRef {
        self.store(chat, agent, LogEntryKind::Message { message })
    }

    /// The main agent delegates to the sub-agent `child`: store the
    /// entries of [`delegation`]. Returns the call's id.
    pub fn delegate(&mut self, chat: &mut ChatState, child: AgentId, start: SpawnOf) -> String {
        let (call, entries) = delegation(child, start);
        for entry in entries {
            let _ = self.give(chat, entry);
        }
        call
    }

    /// Send the client `event` as the host announces it.
    pub fn announce(&mut self, chat: &mut ChatState, event: AgentEvent) -> crate::chat::Redraw {
        self.attached(chat);
        let sent = Sent::Event(event.clone());
        let item = Committed::Event { event };
        let frame = stream_frame(FIXTURE_SESSION, &self.epoch, item);
        let redraw = self.client.apply(chat, frame);
        self.note(chat, &sent);
        redraw
    }

    /// [`Self::store`] or [`Self::announce`] what `sent` is.
    pub fn give(&mut self, chat: &mut ChatState, sent: impl Into<Sent>) -> crate::chat::Redraw {
        match sent.into() {
            Sent::Event(event) => self.announce(chat, event),
            Sent::Entry(agent, entry) => {
                let _ = self.store(chat, agent, entry);
                crate::chat::Redraw(true)
            }
        }
    }

    /// The client attaches, to a host that says `host`: it offers the
    /// cursor it has and applies the block the host serves for it. A
    /// client that attached before attaches again, as after a lost
    /// connection.
    pub fn attach_now(&mut self, chat: &mut ChatState, host: &HostState) {
        self.attach(chat, host);
    }

    /// The session's host is replaced by one that serves under a new
    /// epoch and says `host`, and the client attaches to it. Its cursor
    /// says nothing of the new epoch, so the block starts it afresh.
    pub fn attach_to_new_host(&mut self, chat: &mut ChatState, host: &HostState) {
        self.epoch.push_str("-next");
        self.attach(chat, host);
    }

    /// Store what `sent` is without sending it: what a host commits
    /// while the client is not attached. [`Self::attach_now`] delivers it.
    pub fn store_unseen(&mut self, sent: Sent) -> EntryRef {
        let Sent::Entry(agent, entry) = sent else {
            panic!("an event is not stored");
        };
        self.session.write(agent, entry)
    }

    pub fn lifecycle(&self) -> &AgentLifecycle {
        self.client.lifecycle()
    }

    pub fn client(&self) -> &SessionClient {
        &self.client
    }

    /// The session's log, for a write [`Self::store`] has no shape for.
    /// [`Self::deliver`] sends the client what such a write committed.
    pub fn log(&mut self) -> &mut SessionLog {
        &mut self.session.log
    }

    /// Send the client what the log committed since the last commit it
    /// was sent.
    pub fn deliver(&mut self, chat: &mut ChatState) -> crate::chat::Redraw {
        self.attached(chat);
        self.commit(chat)
    }

    /// The first attach, to a host that runs nothing, unless the client
    /// has attached.
    fn attached(&mut self, chat: &mut ChatState) {
        if !self.client.holds_attachment() {
            self.attach(chat, &HostState::default());
        }
    }

    fn attach(&mut self, chat: &mut ChatState, host: &HostState) {
        let read = self.session.log.client_read();
        let cursor = self.client.cursor();
        let cursor = cursor.filter(|cursor| cursor.epoch == self.epoch);
        let after = cursor.map(|cursor| cursor.seq);
        let settings = chat.footers().settings(AgentId::Main);
        let settings = settings.cloned().expect("a model has its main settings");
        let host = HostState {
            draft_context: self.session.log.draft_context(),
            ..host.clone()
        };
        let frames = attach_frames(FIXTURE_SESSION, &self.epoch, &read, after, settings, &host);
        for frame in frames {
            let _ = self.client.apply(chat, frame);
        }
        self.host = host;
        self.session.sent = read.last_seq();
    }

    /// Send the client the commit of what was stored since the last one.
    fn commit(&mut self, chat: &mut ChatState) -> crate::chat::Redraw {
        match self.session.commit(FIXTURE_SESSION, &self.epoch) {
            Some(frame) => self.client.apply(chat, frame),
            None => crate::chat::Redraw(false),
        }
    }
}

/// The entries a frame carries, as a client reads them.
pub fn entries_of(entries: &aj_wire::Entries<aj_wire::SentEntry>) -> aj_session::Entries {
    let entries = entries.clone();
    entries.read().expect("entries this build reads")
}

/// The messages committed in `frames`, in order, each with its agent.
pub fn stored_messages(
    frames: &[aj_wire::Frame],
) -> Vec<(AgentId, aj_agent::message::AgentMessage)> {
    let mut messages = Vec::new();
    for frame in frames {
        let aj_wire::Frame::Entries { entries, .. } = frame else {
            continue;
        };
        for placed in entries_of(entries).entries {
            if let (Some(agent), aj_session::LogEntryKind::Message { message }) =
                (placed.entry.agent(), &placed.entry.entry)
            {
                messages.push((agent, message.clone()));
            }
        }
    }
    messages
}

/// The frame that says an attach block starts afresh, at the session's
/// first entry and with no entry of its own.
pub fn fresh_block(session: &str, epoch: &str) -> aj_wire::Frame {
    aj_wire::Frame::Entries {
        thread: None,
        session: session.to_string(),
        epoch: epoch.to_string(),
        start: Some(aj_wire::ViewStart {
            from: 1,
            usage: Default::default(),
            sub_usage: Default::default(),
            shown_from: 1,
        }),
        entries: Default::default(),
    }
}

/// The frame of one commit: `message` as the entry at position `seq` of
/// the session's first thread, under the message's id.
pub fn message_entry(
    session: &str,
    epoch: &str,
    seq: u64,
    message: aj_agent::message::AgentMessage,
) -> aj_wire::Frame {
    let entry = aj_session::LogEntry {
        id: message.id().to_string(),
        parent_id: None,
        timestamp: None,
        thread: aj_session::ThreadKind::Main,
        agent_id: None,
        entry: aj_session::LogEntryKind::Message { message },
    };
    let thread = aj_session::ThreadInfo {
        id: aj_session::ThreadId::from_u128(1),
        sub_agent: None,
        parent: None,
    };
    aj_wire::Frame::Entries {
        thread: None,
        session: session.to_string(),
        epoch: epoch.to_string(),
        start: None,
        entries: aj_session::Entries {
            threads: vec![thread],
            entries: vec![aj_session::PlacedEntry {
                seq,
                thread: aj_session::ThreadId::from_u128(1),
                entry: Arc::new(entry),
            }],
        }
        .sent(),
    }
}

/// [`message_entry`] for an entry that shows a notice of `text`: host
/// context with that notice, under the id `entry_id`.
pub fn notice_entry(
    session: &str,
    epoch: &str,
    seq: u64,
    entry_id: &str,
    text: &str,
) -> aj_wire::Frame {
    let notice = Some(text.to_string());
    let mut message =
        aj_agent::message::AgentMessage::internal_context_with_notice(String::new(), notice);
    message.set_id(entry_id.to_string());
    message_entry(session, epoch, seq, message)
}

/// Comparable projection of a [`ChatState`] and the client that folded
/// into it: the equality oracle for reducer-equivalence tests, and the
/// full form of the canonical form's two tiers.
///
/// Two states that would render the same session project onto the
/// same value, so `assert_eq!` on this type answers "did these two folds
/// arrive at the same place". `ChatState` itself is not comparable (no
/// `PartialEq`, and the reducer stamps `Instant::now()` into entries), so
/// this projection is where equality becomes writable. It is also
/// `Serialize`, which is what [`CanonicalState::to_pretty_json`] uses to
/// turn a mismatch into a line-oriented artifact instead of one very long
/// `{:?}` line.
///
/// The full form is the tier for two clients that both saw every frame.
/// A client that was disconnected is held to [`ConvergentState`] instead,
/// which masks what a re-attach cannot recover.
///
/// Deliberately not covered:
///
/// - Wall-clock fields. An `Instant` differs between any two runs.
///   Where the distinction carries meaning it becomes a `finished` flag.
/// - `active_view`. It is client-local view state, not set from the event
///   stream.
/// - Raw [`EntryId`](crate::chat::EntryId)s. Positional order carries the
///   same information without coupling the oracle to append counters,
///   which two folds of the same session legitimately differ on.
/// - A sub-agent box's `latest_activity`: transient detail a re-attach
///   quiesce drops, so two converged states may hold different values.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CanonicalState {
    /// Every agent with a transcript, main first
    /// then subs in index order.
    pub agents: Vec<CanonicalAgent>,
    /// Where each sub-agent's box sits in its parent's transcript,
    /// keyed by sub index.
    pub sub_boxes: BTreeMap<usize, CanonicalLocation>,
    /// The background-task table in task-id order.
    pub tasks: Vec<CanonicalTask>,
    /// The pending messages the client is tracking, in canonical agent
    /// order.
    pub queue: Vec<CanonicalQueue>,
    /// Agents the latest `state` said run, in canonical agent order.
    pub running: Vec<AgentId>,
    /// Agents with an in-flight compaction, in canonical agent order.
    pub compacting: Vec<AgentId>,
}

/// One agent's transcript and the accounting its footer renders.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CanonicalAgent {
    pub agent: AgentId,
    pub entries: Vec<CanonicalEntry>,
    /// The agent's settings snapshot, not a formatted model line: the
    /// line shows only model and thinking, which would make a `speed` or
    /// `verbosity` difference invisible to the oracle even though the
    /// `state` frame carries all four.
    pub settings: Option<AgentSettings>,
    pub context_usage: ContextUsage,
    pub compaction_phase: Option<CompactionPhase>,
}

/// Position of a transcript entry: whose transcript, and where in it.
///
/// `index` is `None` when the recorded entry no longer resolves, which
/// is a dangling-id bug the oracle surfaces rather than hides.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct CanonicalLocation {
    pub agent: AgentId,
    pub index: Option<usize>,
}

/// One tracked background task, without its timings.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CanonicalTask {
    pub id: TaskId,
    pub owner: AgentId,
    pub kind: TaskKind,
    pub label: String,
    pub status: TaskStatus,
    /// The launching call, which is how the task's status finds its cell.
    pub call_id: String,
    /// Where that cell sits in the owner's transcript, so two states that
    /// differ in whether the task has a cell to badge read as different.
    pub cell: Option<usize>,
}

/// One agent's pending messages, as the client is tracking them.
///
/// Only agents with something pending appear. An agent whose queue was
/// drained and an agent a client never heard about render the same empty
/// box, so keeping the emptied entry would report two converged clients as
/// different.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CanonicalQueue {
    pub agent: AgentId,
    /// The queued messages themselves, through `serde_json` like the other
    /// payloads that carry no `PartialEq`. An `AgentMessage`'s id is
    /// `#[serde(skip)]`, so this compares the text a client would show and
    /// not the ids two folds legitimately mint differently.
    pub steering: Vec<Value>,
    pub follow_up: Vec<Value>,
}

/// One transcript entry, kind-tagged.
///
/// Payload types that carry no `PartialEq` (`AssistantMessage`,
/// `UserContent`, `ToolDetails`, `TokenUsage`) are projected through
/// `serde_json::to_value`, which every one of them supports, rather
/// than growing derives across the model crates.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub enum CanonicalEntry {
    User {
        message_id: Option<String>,
        content: Value,
        branch_settings: Option<aj_wire::ThreadSettings>,
    },
    Assistant {
        message_id: Option<String>,
        finalized: bool,
        message: Value,
    },
    Tool {
        call_id: String,
        tool: String,
        args: Value,
        status: ToolStatus,
        details: Option<Value>,
        content: Value,
        task: Option<TaskId>,
    },
    SubAgent {
        child: usize,
        task: String,
        tool_name: String,
        status: SubAgentStatus,
        report: Option<String>,
        background: bool,
        /// Whether the box's runtime clock is frozen.
        finished: bool,
    },
    Compaction {
        tokens_before: u64,
        tokens_after: Option<u64>,
        summary: String,
        entry: Option<String>,
    },
    Notice {
        level: NoticeLevel,
        text: String,
        entry: Option<String>,
    },
    RoundUsage {
        agent: AgentId,
        source_entry: Option<String>,
        usage: Value,
    },
    TaskNotification {
        message_id: Option<String>,
        label: String,
        kind: TaskNotificationKind,
        outcome: TaskOutcome,
        body: String,
    },
}

impl CanonicalEntry {
    /// Whether the row is a transient-only artifact: something the live
    /// stream carried once that no durable entry backs, so no backfill
    /// regenerates it.
    ///
    /// Two shapes qualify. A notice no log entry backs (every locally
    /// raised one) rides a reliable-transient frame, delivered exactly
    /// once. An unfinalized assistant row is the in-flight
    /// streaming text, which the reducer's own quiesce drops on the way
    /// into a re-attach because nothing names it and the durable message
    /// replaces it.
    ///
    /// A notice that does carry an origin is not transient-only: the
    /// entry it derives from is on disk, and a backfill projects the
    /// notice again from it.
    pub fn is_transient_only(&self) -> bool {
        matches!(
            self,
            Self::Notice { entry: None, .. }
                | Self::Assistant {
                    finalized: false,
                    ..
                }
        )
    }
}

/// The convergent tier of the canonical form: a [`CanonicalState`] with
/// every transient-only artifact masked out.
///
/// This is the tier a client that lost its connection can be held to. A
/// reliable-transient frame is delivered once and is never replayed, so a
/// client disconnected across a transient's only delivery window
/// legitimately never has it and no re-attach can hand it over later.
/// Comparing the full form there would assert a promise the protocol does
/// not make. The no-fault comparisons keep the full form,
/// where both clients saw every frame and any difference is a real one.
///
/// The mask is narrow on purpose: it removes what
/// [`CanonicalEntry::is_transient_only`] names and nothing else. Notices
/// with a durable origin, every finalized row and all accounting stay
/// under comparison.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ConvergentState(CanonicalState);

impl CanonicalState {
    /// Project the state `client` folded into `chat`.
    ///
    /// The client supplies lifecycle state. Queue and task snapshots live in
    /// `chat`, where a remote frontend can render them directly.
    pub fn of(chat: &ChatState, client: &SessionClient) -> Self {
        Self::of_reduced(chat, client.lifecycle())
    }

    /// Project a fold that went straight through [`reduce`](crate::chat::reduce)
    /// with no client around it.
    ///
    /// A direct reducer fold only changes the queue if its caller mirrors a
    /// `QueueUpdate` into `chat`, as [`SessionClient`] does.
    pub fn of_reduced(chat: &ChatState, lifecycle: &AgentLifecycle) -> Self {
        let mut ids: Vec<AgentId> = chat.transcripts.keys().copied().collect();
        ids.sort_by_key(|id| agent_order(*id));
        let agents: Vec<CanonicalAgent> = ids
            .iter()
            .map(|&agent| CanonicalAgent {
                agent,
                entries: chat
                    .transcript(agent)
                    .map(|t| t.entries().iter().map(canonical_entry).collect())
                    .unwrap_or_default(),
                settings: chat.footers().settings(agent).cloned(),
                context_usage: chat.footers().context_usage(agent),
                compaction_phase: chat.compaction_phase(agent),
            })
            .collect();

        let sub_boxes = chat
            .sub_boxes
            .iter()
            .map(|(&child, &(agent, entry))| {
                (
                    child,
                    CanonicalLocation {
                        agent,
                        index: position_of(chat, agent, entry),
                    },
                )
            })
            .collect();

        let tasks = chat
            .tasks()
            .iter()
            .map(|(&id, info)| CanonicalTask {
                id,
                owner: info.owner,
                kind: info.kind.clone(),
                label: info.label.clone(),
                status: info.status,
                call_id: info.call_id.clone(),
                cell: chat
                    .render
                    .get(&info.owner)
                    .and_then(|render| {
                        render
                            .tool_index
                            .get(&(None, info.call_id.clone()))
                            .copied()
                    })
                    .and_then(|entry| position_of(chat, info.owner, entry)),
            })
            .collect();

        let mut running = lifecycle.running_agents();
        running.sort_by_key(|id| agent_order(*id));
        let mut compacting = lifecycle.compacting_agents();
        compacting.sort_by_key(|id| agent_order(*id));

        Self {
            agents,
            sub_boxes,
            tasks,
            queue: canonical_queue(chat.queue()),
            running,
            compacting,
        }
    }

    /// The projection of one agent, for tests that assert on a single
    /// transcript.
    pub fn agent(&self, id: AgentId) -> Option<&CanonicalAgent> {
        self.agents.iter().find(|a| a.agent == id)
    }

    /// This state's [`ConvergentState`]: the same projection with every
    /// transient-only row taken out.
    ///
    /// Dropping rows renumbers the transcript, so the recorded locations
    /// (a sub-agent's box, a task's launch cell) move with it. Without
    /// that, two clients that agree on everything but a masked notice
    /// would still read as different at the first location behind it.
    pub fn convergent(&self) -> ConvergentState {
        let mut state = self.clone();
        // The positions the mask took out, per agent, which is what the
        // locations below are renumbered against.
        let mut masked: HashMap<AgentId, Vec<usize>> = HashMap::new();
        for agent in &mut state.agents {
            let mut dropped = Vec::new();
            let mut kept = Vec::with_capacity(agent.entries.len());
            for (index, entry) in std::mem::take(&mut agent.entries).into_iter().enumerate() {
                if entry.is_transient_only() {
                    dropped.push(index);
                } else {
                    kept.push(entry);
                }
            }
            agent.entries = kept;
            masked.insert(agent.agent, dropped);
        }
        for location in state.sub_boxes.values_mut() {
            location.index = renumber(masked.get(&location.agent), location.index);
        }
        for task in &mut state.tasks {
            task.cell = renumber(masked.get(&task.owner), task.cell);
        }
        ConvergentState(state)
    }

    /// Line-oriented rendering, so a mismatch reads as a diff instead of
    /// one very long line.
    pub fn to_pretty_json(&self) -> String {
        pretty(self)
    }
}

/// Where `index` lands once `masked`'s positions are taken out of the
/// transcript, `None` when `index` is one of them.
///
/// A masked row is no longer nameable, and the oracle reports that the
/// same way it reports a dangling id. No location names one today (a box
/// and a launch cell are both durable rows), so that arm is a definition
/// rather than a case with a caller.
fn renumber(masked: Option<&Vec<usize>>, index: Option<usize>) -> Option<usize> {
    let index = index?;
    let masked = masked?;
    if masked.contains(&index) {
        return None;
    }
    Some(index - masked.iter().filter(|&&position| position < index).count())
}

/// The tools the main transcript's cells name, in order.
pub fn main_tools(state: &CanonicalState) -> Vec<String> {
    state
        .agent(AgentId::Main)
        .expect("a main transcript")
        .entries
        .iter()
        .filter_map(|entry| match entry {
            CanonicalEntry::Tool { tool, .. } => Some(tool.clone()),
            _ => None,
        })
        .collect()
}

/// Assert two canonical states are equal, reporting a mismatch as two
/// line-oriented JSON documents plus `context`.
///
/// The full form: for two folds that both saw every frame.
#[track_caller]
pub fn assert_canonical_eq(left: &CanonicalState, right: &CanonicalState, context: &str) {
    assert_tier_eq(left, right, "canonical states", context);
}

/// Assert two convergent tiers are equal, reporting a mismatch the same
/// way [`assert_canonical_eq`] does.
///
/// For a fold that was disconnected: the transient-only artifacts it
/// could not have are masked out of both sides.
#[track_caller]
pub fn assert_convergent_eq(left: &ConvergentState, right: &ConvergentState, context: &str) {
    assert_tier_eq(left, right, "convergent tiers", context);
}

#[track_caller]
fn assert_tier_eq<T: PartialEq + Serialize>(left: &T, right: &T, tier: &str, context: &str) {
    if left != right {
        panic!(
            "{tier} differ ({context})\nleft:\n{}\nright:\n{}",
            pretty(left),
            pretty(right),
        );
    }
}

fn pretty<T: Serialize>(value: &T) -> String {
    serde_json::to_string_pretty(value).expect("the canonical form serializes")
}

/// Every recorded [`EntryId`](crate::chat::EntryId) that no longer names
/// the entry it was recorded for, one description per problem.
///
/// A dangling id renders as a missing sub-agent box, an unroutable task,
/// or a duplicate cell, so the equivalence harness and the reducer's own
/// tests assert on this rather than eyeballing it. Empty for a consistent
/// state.
pub fn dangling_entry_ids(chat: &ChatState) -> Vec<String> {
    let mut problems = Vec::new();
    for (&n, &(parent, entry)) in &chat.sub_boxes {
        match chat.transcript(parent).and_then(|t| t.get(entry)) {
            None => problems.push(format!("sub_boxes[{n}] dangles")),
            Some(found) if !matches!(found.kind, EntryKind::SubAgent(_)) => {
                problems.push(format!("sub_boxes[{n}] does not name a box"));
            }
            Some(_) => {}
        }
    }
    for (&agent, render) in &chat.render {
        let resolves = |entry| chat.transcript(agent).and_then(|t| t.get(entry)).is_some();
        if let Some(entry) = render.current_assistant
            && !resolves(entry)
        {
            problems.push(format!("current_assistant for {agent:?} dangles"));
        }
        for ((_, call_id), &entry) in &render.tool_index {
            if !resolves(entry) {
                problems.push(format!("tool_index[{call_id}] for {agent:?} dangles"));
            }
        }
    }
    // The task table's launch cells resolve through `tool_index`, which
    // the loop above already covers, so it needs no check of its own.
    problems
}

/// Panic unless every recorded entry id still resolves.
#[track_caller]
pub fn assert_no_dangling(chat: &ChatState) {
    let problems = dangling_entry_ids(chat);
    assert!(problems.is_empty(), "dangling entry ids: {problems:?}");
}

/// Total order over agents: main first, then subs by index.
fn agent_order(id: AgentId) -> (u8, usize) {
    match id {
        AgentId::Main => (0, 0),
        AgentId::Sub(n) => (1, n),
    }
}

/// Project a client's queue snapshot: the agents with something pending,
/// in canonical agent order.
///
/// Sorted rather than taken as given, because the two sources of a client's
/// queue disagree on order: `QueueUpdate` frames arrive in mutation order
/// and `caught_up` lists main first.
fn canonical_queue(queue: &QueueState) -> Vec<CanonicalQueue> {
    let mut queues: Vec<CanonicalQueue> = queue
        .queues
        .iter()
        .filter(|agent| !agent.steering.is_empty() || !agent.follow_up.is_empty())
        .map(|agent| CanonicalQueue {
            agent: agent.agent_id,
            steering: agent.steering.iter().map(json).collect(),
            follow_up: agent.follow_up.iter().map(json).collect(),
        })
        .collect();
    queues.sort_by_key(|queue| agent_order(queue.agent));
    queues
}

/// Where `entry` sits in `agent`'s transcript, `None` when it no longer
/// resolves.
fn position_of(chat: &ChatState, agent: AgentId, entry: EntryId) -> Option<usize> {
    chat.transcript(agent)?
        .entries()
        .iter()
        .position(|e| e.id == entry)
}

/// Project a payload that carries no `PartialEq` onto a comparable
/// value. Every one of them is `Serialize`, so this needs no new
/// derives in the model crates.
fn json<T: serde::Serialize + ?Sized>(value: &T) -> Value {
    serde_json::to_value(value).expect("transcript payloads serialize")
}

/// Project one transcript entry.
fn canonical_entry(entry: &Entry) -> CanonicalEntry {
    match &entry.kind {
        EntryKind::User(u) => CanonicalEntry::User {
            message_id: u.message_id.clone(),
            content: json(&u.content),
            branch_settings: u.branch_settings.clone(),
        },
        EntryKind::Assistant(a) => CanonicalEntry::Assistant {
            message_id: a.message_id.clone(),
            finalized: a.finalized,
            message: json(&a.message),
        },
        EntryKind::Tool(t) => CanonicalEntry::Tool {
            call_id: t.call_id.clone(),
            tool: t.tool.clone(),
            args: t.args.clone(),
            status: t.status,
            details: t.details.as_ref().map(json),
            content: json(&*t.content),
            task: t.task,
        },
        EntryKind::SubAgent(s) => CanonicalEntry::SubAgent {
            child: s.child,
            task: s.task.clone(),
            tool_name: s.tool_name.clone(),
            status: s.status,
            report: s.report.clone(),
            background: s.background,
            finished: s.finished_at.is_some(),
        },
        EntryKind::Compaction(c) => CanonicalEntry::Compaction {
            tokens_before: c.tokens_before,
            tokens_after: c.tokens_after,
            summary: c.summary.clone(),
            entry: c.entry.clone(),
        },
        EntryKind::Notice(n) => CanonicalEntry::Notice {
            level: n.level,
            text: n.text.clone(),
            entry: n.entry.clone(),
        },
        EntryKind::RoundUsage(u) => CanonicalEntry::RoundUsage {
            agent: u.agent_id,
            source_entry: u.source_entry.clone(),
            usage: json(&u.usage),
        },
        EntryKind::TaskNotification(n) => CanonicalEntry::TaskNotification {
            message_id: n.message_id.clone(),
            label: n.label.clone(),
            kind: n.kind,
            outcome: n.outcome,
            body: n.body.clone(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use aj_agent::events::AgentEvent;
    use aj_agent::message::AgentMessage;
    use aj_agent::tool::TaskKind;
    use aj_models::streaming::AssistantMessageEvent;
    use aj_models::types::{Message, TextContent, UserContent, UserMessage};
    use aj_wire::Frame;

    use crate::chat::reduce;

    /// The notice a compact that found nothing to compact raises: the
    /// canonical reliable-transient, appending no entry and carrying no
    /// durable identity.
    const TRANSIENT: &str = "Nothing to compact.";

    fn agent_settings() -> AgentSettings {
        AgentSettings {
            context_window: 0,
            provider: "scripted".into(),
            model_id: "scripted".into(),
            thinking: "off".into(),
            thinking_display: "default".into(),
            speed: "standard".into(),
            verbosity: "default".into(),
        }
    }

    /// The response with which the main agent delegates through `call`.
    fn delegating(call: &str) -> AgentMessage {
        let mut response = finalized_text_message("");
        response.content = vec![aj_models::types::AssistantContent::ToolCall(
            aj_models::types::ToolCall {
                is_raw: false,
                id: call.to_string(),
                name: "agent".to_string(),
                arguments: serde_json::json!({"task": "look into it"}),
            },
        )];
        response.stop_reason = StopReason::ToolUse;
        let mut message = AgentMessage::wire(Message::Assistant(response));
        // Fixed, so that two sessions with this response show the same.
        message.set_id("01000000-0000-7000-8000-000000000001".into());
        message
    }

    /// What a client shows that watched one run, optionally with a locally
    /// raised `notice` at the head of it.
    ///
    /// The rows behind the notice are the point: a sub-agent box and a
    /// task's launch cell both record where they sit, so a mask that drops
    /// a row without renumbering leaves them naming the wrong one.
    fn folded(notice: Option<&str>) -> CanonicalState {
        let mut chat = ChatState::new(aj_agent::events::AgentSettings {
            context_window: 200_000,
            ..agent_settings()
        });
        let mut host = Watcher::default();
        if let Some(text) = notice {
            let _ = host.announce(
                &mut chat,
                AgentEvent::Notice {
                    agent_id: AgentId::Main,
                    text: text.to_string(),
                },
            );
        }
        host.message(&mut chat, AgentId::Main, delegating("call-agent"));
        let spawn = LogEntryKind::SubAgentSpawn {
            inherit_context: false,
            task: "look into it".to_string(),
            tool_name: "agent".into(),
            call_id: Some("call-agent".into()),
            background: false,
            settings: agent_settings(),
        };
        host.store(&mut chat, AgentId::Sub(1), spawn);
        let _ = host.announce(
            &mut chat,
            AgentEvent::ToolExecutionStart {
                agent_id: AgentId::Main,
                call_id: "call-1".to_string(),
                tool: "bash".to_string(),
                args: serde_json::json!({"command": "sleep 30"}),
            },
        );
        let _ = host.announce(
            &mut chat,
            AgentEvent::TaskStart {
                agent_id: AgentId::Main,
                task_id: 1,
                call_id: "call-1".to_string(),
                kind: TaskKind::Bash {
                    command: "sleep 30".to_string(),
                },
                label: "sleep 30".to_string(),
            },
        );
        CanonicalState::of(&chat, host.client())
    }

    /// Relative equality cannot reveal a field removed from both sides of the
    /// projection. Pin reducer-owned axes against one exact live fold so shared
    /// observer blindness has an absolute detector.
    #[test]
    fn the_canonical_form_keeps_known_reducer_values_for_the_swept_axes() {
        let mut chat = ChatState::new(aj_agent::events::AgentSettings {
            context_window: 200_000,
            ..agent_settings()
        });
        let mut host = Watcher::default();
        let mut answer = finalized_text_message("answer");
        answer.usage.input = 1_000;
        answer.usage.output = 10;
        answer.usage.cache_write = 50;
        answer.usage.cache_read = 200;
        let announce = |host: &mut Watcher, chat: &mut ChatState, event| {
            let _ = host.announce(chat, event);
        };
        announce(
            &mut host,
            &mut chat,
            AgentEvent::AgentStart {
                agent_id: AgentId::Main,
                assignment_pending: false,
            },
        );
        announce(
            &mut host,
            &mut chat,
            AgentEvent::CompactionStart {
                agent_id: AgentId::Main,
            },
        );
        announce(
            &mut host,
            &mut chat,
            AgentEvent::CompactionProgress {
                agent_id: AgentId::Main,
                phase: CompactionPhase::Saving,
            },
        );
        let answer = AgentMessage::wire(Message::Assistant(answer));
        host.message(&mut chat, AgentId::Main, answer);
        announce(
            &mut host,
            &mut chat,
            AgentEvent::ToolExecutionStart {
                agent_id: AgentId::Main,
                call_id: "call-task".to_string(),
                tool: "bash".to_string(),
                args: serde_json::json!({"command": "sleep 30"}),
            },
        );
        announce(
            &mut host,
            &mut chat,
            AgentEvent::TaskStart {
                agent_id: AgentId::Main,
                task_id: 1,
                call_id: "call-task".to_string(),
                kind: TaskKind::Bash {
                    command: "sleep 30".to_string(),
                },
                label: "sleep 30".to_string(),
            },
        );
        let mut partial = finalized_text_message("half");
        partial.response_id = None;
        announce(
            &mut host,
            &mut chat,
            AgentEvent::MessageUpdate {
                agent_id: AgentId::Main,
                message: AgentMessage::wire(Message::Assistant(partial.clone())),
                event: AssistantMessageEvent::TextDelta {
                    content_index: 0,
                    delta: "half".to_string(),
                    partial,
                },
            },
        );

        let projected = CanonicalState::of(&chat, host.client());
        let main = projected.agent(AgentId::Main).expect("main projection");
        assert_eq!(
            main.context_usage,
            ContextUsage {
                tokens: Some(1_250),
                context_window: 200_000,
            },
            "the model's context accounting remains observable",
        );
        assert_eq!(
            main.compaction_phase,
            Some(CompactionPhase::Saving),
            "the in-flight compaction phase remains observable",
        );
        assert_eq!(
            projected.tasks,
            vec![CanonicalTask {
                id: 1,
                owner: AgentId::Main,
                kind: TaskKind::Bash {
                    command: "sleep 30".to_string(),
                },
                label: "sleep 30".to_string(),
                status: TaskStatus::Running,
                call_id: "call-task".to_string(),
                cell: Some(2),
            }],
            "the complete task and its output destination remain observable",
        );
        assert_eq!(
            projected.running,
            vec![AgentId::Main],
            "the in-flight agent set remains observable",
        );
        assert_eq!(
            projected.compacting,
            vec![AgentId::Main],
            "the in-flight compaction set remains observable",
        );
    }

    /// Queue snapshots are written by [`SessionClient`], not the reducer. Pin
    /// the exact payloads after the real client fold so retaining only their
    /// counts cannot satisfy the observer.
    #[test]
    fn the_canonical_form_keeps_exact_client_queue_payloads() {
        let session = "known-session";
        let epoch = "known-epoch";
        let mut chat = ChatState::new(aj_agent::events::AgentSettings {
            context_window: 200_000,
            ..agent_settings()
        });
        let mut client = SessionClient::new(session.to_string());
        let _ = client.apply(
            &mut chat,
            Frame::State {
                thread: None,
                turn_interrupted: false,
                session: session.to_string(),
                epoch: epoch.to_string(),
                opens_block: true,
                working: false,
                settings: agent_settings(),
                oracle_settings: None,
                goal: None,
                turn_outcome: None,
                credential_warning: None,
                sub_agents: aj_wire::LiveSubAgents::default(),
                task_notifications: Vec::new(),
                draft_context: None,
            },
        );
        let _ = client.apply(&mut chat, fresh_block(session, epoch));
        let _ = client.apply(
            &mut chat,
            Frame::CaughtUp {
                thread: None,
                session: session.to_string(),
                epoch: epoch.to_string(),
                last_seq: 0,
                tasks: Default::default(),
                queues: Default::default(),
            },
        );
        let _ = client.apply(
            &mut chat,
            Frame::Event {
                thread: None,
                session: session.to_string(),
                epoch: epoch.to_string(),
                event: AgentEvent::QueueUpdate {
                    agent_id: AgentId::Main,
                    steering: vec![AgentMessage::wire(Message::User(UserMessage {
                        content: vec![UserContent::Text(TextContent {
                            text: "steer exactly".to_string(),
                            text_signature: None,
                        })],
                        timestamp: 11,
                    }))],
                    follow_up: vec![AgentMessage::wire(Message::User(UserMessage {
                        content: vec![UserContent::Text(TextContent {
                            text: "follow exactly".to_string(),
                            text_signature: None,
                        })],
                        timestamp: 22,
                    }))],
                }
                .into(),
            },
        );

        let projected = CanonicalState::of(&chat, &client);
        assert_eq!(
            projected.queue,
            vec![CanonicalQueue {
                agent: AgentId::Main,
                steering: vec![serde_json::json!({
                    "role": "user",
                    "content": [{
                        "type": "text",
                        "text": "steer exactly",
                    }],
                    "timestamp": 11,
                })],
                follow_up: vec![serde_json::json!({
                    "role": "user",
                    "content": [{
                        "type": "text",
                        "text": "follow exactly",
                    }],
                    "timestamp": 22,
                })],
            }],
            "the exact steering and follow-up payloads remain observable",
        );
    }

    /// The property the fault-injection sweep rests on: a client that was
    /// disconnected across a transient notice's only delivery window lands
    /// where a client that got it lands, once both are masked.
    #[test]
    fn the_convergent_tier_masks_a_notice_no_entry_backs() {
        let with = folded(Some(TRANSIENT));
        let without = folded(None);

        // Name the harm the renumbering answers before the whole-state
        // comparison runs into it: every row behind the notice sits one
        // position further down.
        let box_at = |state: &CanonicalState| state.sub_boxes[&1].index;
        assert_eq!(
            box_at(&with),
            box_at(&without).map(|index| index + 1),
            "the notice pushed the rows behind it down",
        );
        assert_convergent_eq(
            &with.convergent(),
            &without.convergent(),
            "a fold that missed a transient notice",
        );
    }

    /// The other half of the tier distinction: the full form is where a
    /// transient notice is still compared, so two folds that both saw
    /// every frame are held to it.
    #[test]
    fn the_full_form_keeps_the_notice_the_convergent_tier_masks() {
        let with = folded(Some(TRANSIENT));
        let main = with.agent(AgentId::Main).expect("a main transcript");
        assert!(
            main.entries.iter().any(|entry| matches!(
                entry,
                CanonicalEntry::Notice { text, entry: None, .. } if text == TRANSIENT
            )),
            "the full form holds the transient notice: {:?}",
            main.entries,
        );
        assert_ne!(
            with,
            folded(None),
            "so two folds that differ only in it read as different",
        );
    }

    /// The mask is narrow: a notice a log entry backs is regenerated by a
    /// backfill, so a re-attached client has it and both tiers compare it.
    #[test]
    fn the_convergent_tier_keeps_a_notice_a_log_entry_backs() {
        let settings = || aj_agent::events::AgentSettings {
            context_window: 200_000,
            ..agent_settings()
        };
        // A settings entry after a message shows a notice. The same
        // session without it shows none.
        let shown = |change: bool| {
            let (mut chat, mut host) = (ChatState::new(settings()), Watcher::default());
            let prompt = aj_models::types::UserMessage::text("hello");
            let prompt = aj_models::types::Message::User(prompt);
            host.message(
                &mut chat,
                AgentId::Main,
                aj_agent::message::AgentMessage::wire(prompt),
            );
            if change {
                let level = "high".to_string();
                let change = LogEntryKind::ThinkingChange { level };
                host.store(&mut chat, AgentId::Main, change);
            }
            CanonicalState::of(&chat, host.client())
        };

        assert_ne!(
            shown(true).convergent(),
            shown(false).convergent(),
            "a projected state notice survives the mask",
        );
    }

    /// In-flight text is not recoverable until a finalized message backs it.
    #[test]
    fn the_convergent_tier_masks_the_in_flight_streaming_row() {
        let mut chat = ChatState::new(aj_agent::events::AgentSettings {
            context_window: 200_000,
            ..agent_settings()
        });
        let mut lifecycle = AgentLifecycle::default();
        let mut partial = finalized_text_message("half a th");
        partial.response_id = None;
        let _ = reduce(
            &mut chat,
            &mut lifecycle,
            AgentEvent::MessageUpdate {
                agent_id: AgentId::Main,
                message: aj_agent::message::AgentMessage::wire(
                    aj_models::types::Message::Assistant(partial.clone()),
                ),
                event: AssistantMessageEvent::TextDelta {
                    content_index: 0,
                    delta: "half a th".to_string(),
                    partial,
                },
            },
        );
        let streaming = CanonicalState::of_reduced(&chat, &lifecycle);
        let quiet = CanonicalState::of_reduced(
            &ChatState::new(aj_agent::events::AgentSettings {
                context_window: 200_000,
                ..agent_settings()
            }),
            &AgentLifecycle::default(),
        );

        assert!(
            streaming
                .agent(AgentId::Main)
                .expect("a main transcript")
                .entries
                .iter()
                .any(|entry| matches!(
                    entry,
                    CanonicalEntry::Assistant {
                        finalized: false,
                        ..
                    }
                )),
            "the fold is mid-message",
        );
        assert_ne!(streaming, quiet, "the full form keeps the open row");
        assert_convergent_eq(
            &streaming.convergent(),
            &quiet.convergent(),
            "a fold whose in-flight text a re-attach would drop",
        );
    }
}
