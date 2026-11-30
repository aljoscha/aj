//! The HTTP transport end to end, and the reducer-equivalence harness.
//!
//! Everything here runs a real host over the scripted provider behind a real
//! loopback server, so the bytes under test are the bytes a remote client
//! sees. Three groups:
//!
//! - the identity gate, against a faked whois resolver,
//! - the routes: the handshake, the reads, the mutations, and the status
//!   vocabulary,
//! - reducer equivalence: one client attached in process as the oracle and
//!   one through HTTP, folded with the same [`SessionClient`] and compared on
//!   [`CanonicalState`], including the fault-injection variant that cuts the
//!   stream and re-attaches with a cursor. The no-fault comparisons use the
//!   full canonical form, the seeded cut sweep uses its convergent tier,
//!   which masks the rows no durable entry backs. The hand-placed cuts
//!   further down stay on the full form:
//!   no transient goes missing across those cuts, so the stronger tier
//!   holds and there is no reason to give it up.
//!
//! Every wait is bounded by [`DEADLINE`], so a wedged host fails a test
//! instead of hanging CI.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use aj_agent::events::{AgentEvent, AgentId, AgentSettings};
use aj_app::chat::{ChatState, SubAgentStatus};
use aj_app::cli::args::Args;
use aj_app::client::SessionClient;
use aj_app::host::{AttachRequest, Attachment, Command, CommandOutcome, HostSetup, SessionHost};
use aj_app::session_setup::RunConfigSnapshot;
use aj_app::settings::ConfigLayers;
use aj_app::test_support::{
    CanonicalAgent, CanonicalEntry, CanonicalState, ConvergentState, assert_canonical_eq,
    assert_convergent_eq, assert_no_dangling, finalized_text_message, queue_follow_up, queued_kind,
    scripted_model_info,
};
use aj_conf::{Config, ConfigLayer};
use aj_models::auth::AuthStorage;
use aj_models::provider::Provider;
use aj_models::registry::ModelInfo;
use aj_models::scripted::{ExhaustedBehavior, ScriptedProvider};
use aj_models::streaming::AssistantMessageEventStream;
use aj_models::types::{
    AssistantContent, AssistantMessage, Context, Message, SimpleStreamOptions, StopReason,
    StreamOptions, ToolCall,
};
use aj_session::ProjectSessions;
use aj_wire::{
    ArchiveRequest, CancelRequest, CompactRequest, CreateSessionRequest, Cursor, DecodedFrame,
    ErrorResponse, Frame, HeadRequest, ModelSelection, PROTOCOL_VERSION, PromptInput,
    PromptRequest, QueueOperation, QueueRequest, SessionSettings, SessionSummary, SettingsRequest,
    SteerRequest, TagRequest,
};
use async_trait::async_trait;
use reqwest::StatusCode;
use tempfile::TempDir;

pub(crate) mod provider_usage;

#[cfg(target_os = "linux")]
mod stream_profile;

use super::*;
use crate::control::{Control, ControlError, ControlFrame};
use crate::remote::identity::{
    AJ_CONTROL_CAPABILITY, IdentityError, PeerIdentity, WhoisResolver, peer_identity_from_whois,
};

/// Every wait in this file is bounded by this.
const DEADLINE: Duration = Duration::from_secs(20);

/// How long a settled stream has to prove it is not settled after all.
///
/// Longer than the host's own coalescing ticks (the `list` publisher's,
/// [`LIST_COALESCE`] on every host these tests build, is the longest), short
/// enough that a comparison at quiescence stays cheap.
const QUIET: Duration = LIST_COALESCE.saturating_add(Duration::from_millis(100));

/// The `list` coalescing tick of every host [`host_setup`] builds. Shorter
/// than the production default, which would put a second into every wait for
/// a quiet stream.
const LIST_COALESCE: Duration = Duration::from_millis(200);

/// Whether `frame` commits an entry `wanted` accepts.
fn commits(frame: &Frame, wanted: impl Fn(&aj_session::LogEntry) -> bool) -> bool {
    let Frame::Entries { entries, .. } = frame else {
        return false;
    };
    let entries = aj_app::test_support::entries_of(entries).entries;
    entries.iter().any(|placed| wanted(&placed.entry))
}

/// Whether `entry` ends a sub-agent's run.
fn ends_a_run(entry: &aj_session::LogEntry) -> bool {
    matches!(entry.entry, aj_session::LogEntryKind::SubAgentEnd { .. })
}

/// Await `future`, failing the test rather than hanging.
pub(crate) async fn bounded<T>(what: &str, future: impl Future<Output = T>) -> T {
    match tokio::time::timeout(DEADLINE, future).await {
        Ok(value) => value,
        Err(_) => panic!(
            "timed out after {DEADLINE:?} of real time waiting for {what}. This load-sensitive \
             integration phase may reflect scheduler starvation as well as a protocol stall"
        ),
    }
}

pub(crate) fn addr(text: &str) -> SocketAddr {
    text.parse().expect("a socket address")
}

/// A snapshot sink for a prompt-history read whose caller wants only the
/// final value.
pub(crate) fn history_updates() -> tokio::sync::watch::Sender<aj_wire::PromptHistory> {
    tokio::sync::watch::channel(aj_wire::PromptHistory::default()).0
}

/// One session to attach, with no cursor.
fn attach(session: &str) -> AttachRequest {
    AttachRequest {
        session: session.to_string(),
        cursor: None,
    }
}

/// The first `error` frame on `events`: the session it refuses, its code, and
/// its message.
async fn refusal(events: &mut RemoteEvents) -> (String, String, String) {
    bounded("a session-scoped refusal", async {
        loop {
            match events.recv().await {
                Some(Ok(Frame::Error {
                    session,
                    code,
                    message,
                    ..
                })) => return (session, code, message),
                Some(Ok(_)) => continue,
                Some(Err(err)) => panic!("the stream failed: {err}"),
                None => panic!("the stream ended before any session was refused"),
            }
        }
    })
    .await
}

// ---------------------------------------------------------------------------
// The identity gate
// ---------------------------------------------------------------------------

/// A resolver with a fixed answer, recording the peers it was asked about.
pub(crate) struct FakeWhois {
    answer: Result<PeerIdentity, String>,
    asked: StdMutex<Vec<SocketAddr>>,
}

impl FakeWhois {
    fn resolving(identity: PeerIdentity) -> Arc<Self> {
        Arc::new(Self {
            answer: Ok(identity),
            asked: StdMutex::new(Vec::new()),
        })
    }

    pub(crate) fn failing() -> Arc<Self> {
        Arc::new(Self {
            answer: Err("tailscaled is not running".to_string()),
            asked: StdMutex::new(Vec::new()),
        })
    }

    /// The same resolver as a trait object, so a test can keep the concrete
    /// handle and still hand the gate its resolver.
    fn resolver(self: &Arc<Self>) -> Arc<dyn WhoisResolver> {
        let concrete: Arc<Self> = Arc::clone(self);
        concrete
    }

    fn asked(&self) -> Vec<SocketAddr> {
        self.asked.lock().expect("asked mutex poisoned").clone()
    }
}

#[async_trait]
impl WhoisResolver for FakeWhois {
    async fn resolve(&self, peer: SocketAddr) -> Result<PeerIdentity, IdentityError> {
        self.asked.lock().expect("asked mutex poisoned").push(peer);
        self.answer
            .clone()
            .map_err(|reason| IdentityError::Lookup(reason.into()))
    }
}

/// A peer with a user behind it.
fn user_peer(login: &str) -> PeerIdentity {
    PeerIdentity {
        login: Some(login.to_string()),
        node: "laptop".to_string(),
        tags: Vec::new(),
        capabilities: BTreeSet::new(),
    }
}

/// A tagged node, which has no login at all.
fn tagged_peer(capabilities: &[&str]) -> PeerIdentity {
    PeerIdentity {
        login: None,
        node: "aj-vm".to_string(),
        tags: vec!["tag:aj-host".to_string()],
        capabilities: capabilities.iter().map(|cap| cap.to_string()).collect(),
    }
}

#[test]
fn auth_modes_round_trip_their_names() {
    for (name, mode) in [
        ("local", IdentityMode::Local),
        ("tailscale", IdentityMode::Tailscale),
        ("open", IdentityMode::Open),
    ] {
        assert_eq!(name.parse::<IdentityMode>(), Ok(mode));
        assert_eq!(mode.to_string(), name);
    }
    assert!(
        "Local".parse::<IdentityMode>().is_err(),
        "the names are exact",
    );
    assert!("".parse::<IdentityMode>().is_err());
}

#[tokio::test]
async fn local_mode_accepts_loopback_and_refuses_everyone_else() {
    let gate = IdentityGate::local();
    for peer in [
        "127.0.0.1:44444",
        "127.0.0.2:1",
        "[::1]:44444",
        // What a dual-stack listener reports for an IPv4 loopback peer.
        "[::ffff:127.0.0.1]:44444",
    ] {
        assert!(
            gate.authorize(addr(peer))
                .await
                .expect("loopback")
                .is_none(),
            "{peer} is this machine, and local mode resolves no identity for it",
        );
    }
    let err = gate
        .authorize(addr("100.101.102.103:44444"))
        .await
        .expect_err("a tailnet peer is not loopback");
    assert!(matches!(err, IdentityError::Forbidden(_)), "got {err:?}");
}

/// Serving a non-loopback address in `local` mode would serve it
/// unauthenticated, so the gate refuses at start-up rather than answering 403
/// forever.
#[test]
fn local_mode_refuses_an_unsafe_bind() {
    let gate = IdentityGate::local();
    for address in ["0.0.0.0:6161", "100.101.102.103:6161", "[::]:6161"] {
        let err = gate
            .validate_bind(addr(address))
            .expect_err("local mode protects nothing there");
        assert!(matches!(err, IdentityError::UnsafeBind(_)), "got {err:?}");
    }
    for address in ["127.0.0.1:6161", "[::1]:6161", "127.0.0.1:0"] {
        gate.validate_bind(addr(address)).expect("loopback is fine");
    }
    // The other modes are the operator's explicit choice, so neither
    // restricts the bind.
    IdentityGate::open()
        .validate_bind(addr("0.0.0.0:6161"))
        .expect("open mode serves anything");
    IdentityGate::tailscale([], FakeWhois::failing())
        .validate_bind(addr("100.101.102.103:6161"))
        .expect("a tailnet address is the point of tailscale mode");
}

#[tokio::test]
async fn tailscale_mode_accepts_an_allowlisted_login() {
    let whois = FakeWhois::resolving(user_peer("alice@github"));
    let gate = IdentityGate::tailscale(["alice@github".to_string()], whois.resolver());

    let identity = gate
        .authorize(addr("100.101.102.103:44444"))
        .await
        .expect("an allowlisted login")
        .expect("tailscale mode resolves an identity");

    assert_eq!(identity.login.as_deref(), Some("alice@github"));
    assert_eq!(
        whois.asked(),
        vec![addr("100.101.102.103:44444")],
        "the gate looks up the peer it was handed",
    );
}

/// A tagged node has no login to allowlist, so the app capability is the only
/// way in.
#[tokio::test]
async fn tailscale_mode_accepts_a_tagged_node_carrying_the_capability() {
    let whois = FakeWhois::resolving(tagged_peer(&[AJ_CONTROL_CAPABILITY]));
    let gate = IdentityGate::tailscale([], whois.resolver());

    let identity = gate
        .authorize(addr("100.64.0.9:33333"))
        .await
        .expect("the capability lets a tagged node in")
        .expect("an identity");
    assert!(identity.login.is_none(), "a tagged node has no login");
    assert_eq!(identity.tags, vec!["tag:aj-host".to_string()]);

    // The same node without the grant is refused, so the capability is doing
    // the work rather than the tag.
    let ungranted = IdentityGate::tailscale([], FakeWhois::resolving(tagged_peer(&[])));
    let err = ungranted
        .authorize(addr("100.64.0.9:33333"))
        .await
        .expect_err("no login, no capability");
    assert!(matches!(err, IdentityError::Forbidden(_)), "got {err:?}");
}

#[tokio::test]
async fn tailscale_mode_refuses_an_unlisted_login() {
    let gate = IdentityGate::tailscale(
        ["alice@github".to_string()],
        FakeWhois::resolving(user_peer("bob@github")),
    );
    let err = gate
        .authorize(addr("100.101.102.103:44444"))
        .await
        .expect_err("bob is not on the list");
    assert!(matches!(err, IdentityError::Forbidden(_)), "got {err:?}");
}

/// A lookup that cannot answer fails closed: a broken tailscaled must not
/// turn into an open control port.
#[tokio::test]
async fn tailscale_mode_fails_closed_when_the_lookup_fails() {
    let gate = IdentityGate::tailscale(["alice@github".to_string()], FakeWhois::failing());
    let err = gate
        .authorize(addr("100.101.102.103:44444"))
        .await
        .expect_err("an unresolvable peer is refused");
    assert!(matches!(err, IdentityError::Lookup(_)), "got {err:?}");

    // Including for a loopback peer: in tailscale mode nothing is exempt.
    let err = gate
        .authorize(addr("127.0.0.1:44444"))
        .await
        .expect_err("loopback is not a bypass");
    assert!(matches!(err, IdentityError::Lookup(_)), "got {err:?}");
}

#[tokio::test]
async fn open_mode_accepts_every_peer() {
    let gate = IdentityGate::open();
    for peer in ["127.0.0.1:1", "10.0.2.15:2", "[2001:db8::1]:3"] {
        assert!(
            gate.authorize(addr(peer)).await.expect("open").is_none(),
            "open mode resolves no identity",
        );
    }
}

/// The daemon's answer is much larger than what the gate needs, and it grows.
#[test]
fn the_whois_answer_is_parsed_down_to_what_the_gate_checks() {
    let raw = br#"{
        "Node": {
            "ID": 42,
            "Name": "laptop.tail-scale.ts.net.",
            "Addresses": ["100.101.102.103/32"],
            "SomethingNewer": {"nested": true}
        },
        "UserProfile": {
            "ID": 7,
            "LoginName": "alice@github",
            "DisplayName": "Alice"
        },
        "CapMap": {
            "github.com/aljoscha/aj/cap/control": [{"role": "owner"}],
            "example.com/cap/other": null
        }
    }"#;

    let identity = peer_identity_from_whois(raw).expect("the answer parses");

    assert_eq!(identity.login.as_deref(), Some("alice@github"));
    assert_eq!(identity.node, "laptop.tail-scale.ts.net.");
    assert!(identity.tags.is_empty());
    assert!(identity.capabilities.contains(AJ_CONTROL_CAPABILITY));
    assert!(identity.capabilities.contains("example.com/cap/other"));
}

/// A tagged node's whois answer carries a synthetic user profile. Treating
/// `tagged-devices` as a login would let one allowlist entry admit every
/// tagged node in the tailnet.
#[test]
fn a_tagged_node_reports_no_login() {
    let raw = br#"{
        "Node": {"Name": "aj-vm.tail-scale.ts.net.", "Tags": ["tag:aj-host"]},
        "UserProfile": {"LoginName": "tagged-devices", "DisplayName": "Tagged Devices"},
        "CapMap": {}
    }"#;

    let identity = peer_identity_from_whois(raw).expect("the answer parses");

    assert!(
        identity.login.is_none(),
        "tags are authoritative for a node"
    );
    assert_eq!(identity.tags, vec!["tag:aj-host".to_string()]);
    assert!(identity.capabilities.is_empty());
}

#[test]
fn an_unparseable_whois_answer_is_a_lookup_failure() {
    let err = peer_identity_from_whois(b"not json").expect_err("garbage does not parse");
    assert!(matches!(err, IdentityError::Lookup(_)), "got {err:?}");
}

// ---------------------------------------------------------------------------
// The fixture: a real host behind a real loopback server
// ---------------------------------------------------------------------------

/// The scripted settings every session in this file starts under.
fn settings() -> AgentSettings {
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

pub(crate) fn scripted(
    messages: Vec<AssistantMessage>,
    chunk_size: usize,
    chunk_delay: Duration,
) -> Arc<ScriptedProvider> {
    Arc::new(
        ScriptedProvider::from_messages(messages, chunk_size, chunk_delay)
            .on_exhausted(ExhaustedBehavior::Panic),
    )
}

/// In-process account of every provider call made by an observed fixture.
///
/// The count advances before delegation so an exhausted scripted provider is
/// still visible here even when its panic belongs to a detached turn worker.
struct InferenceObservation {
    scripted: usize,
    attempts: AtomicUsize,
}

impl InferenceObservation {
    fn new(scripted: usize) -> Self {
        Self {
            scripted,
            attempts: AtomicUsize::new(0),
        }
    }

    fn record_attempt(&self) {
        self.attempts.fetch_add(1, Ordering::SeqCst);
    }

    fn attempts(&self) -> usize {
        self.attempts.load(Ordering::SeqCst)
    }

    fn assert_attempts(&self, expected: usize) {
        assert_eq!(
            self.attempts(),
            expected,
            "the host attempted an unexpected number of inferences in this route phase",
        );
    }

    /// Assert both sides of strict fixture consumption after host quiescence.
    fn assert_consumed_exactly(&self, expected: usize) {
        assert_eq!(
            self.scripted, expected,
            "the fixture supplied an unexpected number of inference scripts",
        );
        assert_eq!(
            self.attempts(),
            expected,
            "the host attempted a different number of inferences than scripted",
        );
    }
}

/// A strict scripted provider whose calls remain observable by its owning test.
struct ObservedScriptedProvider {
    inner: Arc<ScriptedProvider>,
    observation: Arc<InferenceObservation>,
}

impl Provider for ObservedScriptedProvider {
    fn stream(
        &self,
        model: &ModelInfo,
        context: &Context,
        options: &StreamOptions,
    ) -> AssistantMessageEventStream {
        self.observation.record_attempt();
        self.inner.stream(model, context, options)
    }

    fn stream_simple(
        &self,
        model: &ModelInfo,
        context: &Context,
        options: &SimpleStreamOptions,
    ) -> AssistantMessageEventStream {
        self.observation.record_attempt();
        self.inner.stream_simple(model, context, options)
    }
}

fn observed_scripted(
    messages: Vec<AssistantMessage>,
) -> (Arc<dyn Provider>, Arc<InferenceObservation>) {
    let observation = Arc::new(InferenceObservation::new(messages.len()));
    let provider: Arc<dyn Provider> = Arc::new(ObservedScriptedProvider {
        inner: scripted(messages, 0, Duration::ZERO),
        observation: Arc::clone(&observation),
    });
    (provider, observation)
}

/// The config a test host reads, with bash's spill files aimed inside `dir`.
///
/// A background task's spill is persisted by contract, so left at the ambient
/// temp directory it would outlive the test that started the task.
fn harness_config(dir: &TempDir) -> Config {
    Config {
        spill_dir: Some(dir.path().join("spill").to_string_lossy().into_owned()),
        ..Config::default()
    }
}

/// The process-wide handles a test host is built over: the config its sessions
/// read, and the layers a persisting settings change would write.
///
/// Held by the caller as well as the host, so a test can assert that a remote
/// session-only change touched neither.
#[derive(Clone)]
pub(crate) struct HostHandles {
    pub(crate) auth: AuthStorage,
    pub(crate) config: Arc<StdMutex<Config>>,
    pub(crate) layers: Arc<StdMutex<ConfigLayers>>,
}

impl HostHandles {
    pub(crate) fn new(dir: &TempDir) -> Self {
        Self {
            auth: AuthStorage::for_test(dir.path().join("auth.json")),
            config: Arc::new(StdMutex::new(harness_config(dir))),
            layers: Arc::new(StdMutex::new(ConfigLayers {
                user: Config::default(),
                project: ConfigLayer::default(),
                project_path: None,
                writes: Default::default(),
            })),
        }
    }
}

/// A host over `dir`'s session store, running `provider` and calling itself
/// `name`, or deriving a name from `dir` where that is `None`.
///
/// The one recipe for a test host in this crate: the transport fixture, the
/// second host of a lock conflict and the gateway's upstreams all come from
/// here, so what "a test host" is stays in one place.
pub(crate) fn scripted_host(
    dir: &TempDir,
    provider: Arc<dyn Provider>,
    handles: HostHandles,
    name: Option<&str>,
) -> SessionHost {
    scripted_host_with_run_config(dir, snapshot(provider), handles, name)
}

/// The shared test-host recipe with an asserted base run config.
fn scripted_host_with_run_config(
    dir: &TempDir,
    run_config: RunConfigSnapshot,
    handles: HostHandles,
    name: Option<&str>,
) -> SessionHost {
    SessionHost::new(host_setup(dir, run_config, handles, name))
        .expect("a host over the temp store")
}

pub(crate) fn host_setup(
    dir: &TempDir,
    run_config: RunConfigSnapshot,
    handles: HostHandles,
    name: Option<&str>,
) -> HostSetup {
    HostSetup {
        config: handles.config,
        layers: handles.layers,
        catalog: Arc::new(vec![catalog_model()]),
        defaults: aj_app::session_setup::RunConfigDefaults::fixed(run_config),
        restore: None,
        persistence: ProjectSessions::new(dir.path().join("sessions")),
        auth: handles.auth,
        working_directory: dir.path().to_path_buf(),
        name: name.map(str::to_string),
        idle_grace: None,
        live_capacity: None,
        list_coalesce: Some(LIST_COALESCE),
    }
}

pub(crate) fn snapshot(provider: Arc<dyn Provider>) -> RunConfigSnapshot {
    {
        let main = aj_app::session_setup::ModelConfig {
            provider,
            model_info: Arc::new(scripted_model_info()),
            stream_options: aj_models::types::StreamOptions::default(),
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
}

/// The one row in the host's catalog: a real API, so a model change resolves
/// a provider, with credentials that resolve lazily and are never needed
/// because no turn runs after a switch to it.
///
/// The scripted bundle every session actually runs is deliberately *not* in
/// the catalog: its api has no provider registered, so a host that tried to
/// rebuild it would refuse. The catalog fallback for the host's injected
/// model is what keeps `scripted/scripted` resolvable anyway.
fn catalog_model() -> ModelInfo {
    ModelInfo {
        provider: "openai".to_string(),
        api: "openai-responses".to_string(),
        id: "gpt-catalog".to_string(),
        name: "gpt-catalog".to_string(),
        base_url: "https://catalog.example/v1".to_string(),
        ..scripted_model_info()
    }
}

/// A message that calls `tool` and stops for its result.
fn calling(text: &str, call_id: &str, tool: &str, args: serde_json::Value) -> AssistantMessage {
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

/// A turn that reads the goal, then answers.
fn tool_turn() -> Vec<AssistantMessage> {
    vec![
        calling(
            "let me check the list",
            "call-1",
            "get_goal",
            serde_json::json!({}),
        ),
        finalized_text_message("nothing on it"),
    ]
}

/// A turn that delegates to a blocking sub-agent, then answers. Parent and
/// child share the provider, so the scripts are consumed in run order.
fn sub_agent_turn() -> Vec<AssistantMessage> {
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

/// A real Bash process blocks in its builtin `read` until the test releases
/// it. Accepting its connection proves the process reached the gate, rather
/// than merely having a tool-start event queued. Dropping the gate closes its
/// sockets and unblocks the process on failure too, without a helper process
/// or scratch file.
/// Requires Bash's network redirections, available in the standard CI Bash.
struct BashGate {
    listener: tokio::net::TcpListener,
    process: Option<tokio::net::TcpStream>,
}

fn assert_terminal_status(client: &Attached, directory_working: bool, expected: &str) {
    let status = crate::program_status::Status::for_session(
        &client.client,
        &client.chat,
        directory_working,
        true,
        false,
    );
    let mut bytes = Vec::new();
    crate::program_status::Reporter::new()
        .update(&mut bytes, status)
        .expect("write terminal status");
    assert_eq!(
        bytes,
        format!("\x1b]7501;state={expected}:app=aj\x1b\\").as_bytes()
    );
}

async fn finish_status_turn(client: &mut Attached) -> Vec<Frame> {
    client
        .pump_until("the live terminal state", |frame| {
            matches!(
                frame,
                Frame::State {
                    opens_block: false,
                    working: false,
                    turn_outcome: Some(_),
                    ..
                }
            )
        })
        .await
}

async fn assert_turn_terminal_status(
    message: AssistantMessage,
    outcome: aj_wire::TurnOutcome,
    status: &str,
) {
    let fixture = Fixture::new(vec![message]).await;
    let session = fixture.create().await;
    let mut local = fixture.oracle(&session).await;
    let mut remote = fixture.remote(&session).await;
    local.finish_idle_attach().await;
    remote.finish_idle_attach().await;
    fixture.prompt(&session, "run").await;
    for client in [&mut local, &mut remote] {
        finish_status_turn(client).await;
        assert_eq!(client.client.turn_outcome(), Some(outcome));
        assert_terminal_status(client, false, status);
        if matches!(
            outcome,
            aj_wire::TurnOutcome::Completed | aj_wire::TurnOutcome::Failed
        ) {
            client.client.acknowledge_turn_outcome();
            assert_eq!(client.client.turn_outcome(), None);
            assert_terminal_status(client, false, "idle");
        }
    }
    fixture.shutdown().await;
}

#[tokio::test]
async fn terminal_status_reports_done_after_completion() {
    assert_turn_terminal_status(
        finalized_text_message("done"),
        aj_wire::TurnOutcome::Completed,
        "done",
    )
    .await;
}

#[tokio::test]
async fn terminal_status_reports_error_after_terminal_provider_failure() {
    use aj_models::types::{AssistantError, ErrorCategory};

    let mut failure = finalized_text_message("");
    failure.stop_reason = StopReason::Error;
    failure.error = Some(AssistantError::new(
        ErrorCategory::InvalidRequest,
        "invalid request",
    ));
    assert_turn_terminal_status(failure, aj_wire::TurnOutcome::Failed, "error").await;
}

#[tokio::test]
async fn terminal_status_reports_idle_after_explicit_yield() {
    assert_turn_terminal_status(
        calling("", "wait", "wait", serde_json::json!({})),
        aj_wire::TurnOutcome::Waiting,
        "idle",
    )
    .await;
}

#[tokio::test]
async fn terminal_status_keeps_a_yielded_active_goal_idle_after_reattach() {
    use aj_agent::goal::{GoalAction, GoalStatus};
    let fixture = Fixture::new(vec![calling("", "wait", "wait", serde_json::json!({}))]).await;
    let session = fixture.create().await;
    let mut local = fixture.oracle(&session).await;
    let mut remote = fixture.remote(&session).await;
    local.finish_idle_attach().await;
    remote.finish_idle_attach().await;
    fixture
        .host
        .command(
            &session,
            Command::Goal(
                GoalAction::Create {
                    objective: "wait for input".into(),
                    token_budget: None,
                }
                .into(),
            ),
        )
        .await
        .unwrap();
    for client in [&mut local, &mut remote] {
        finish_status_turn(client).await;
        assert_eq!(
            client.chat.goal.as_ref().unwrap().status,
            GoalStatus::Active
        );
        assert!(client.chat.tasks().is_empty());
        assert_terminal_status(client, false, "idle");
        client.reattach().await;
        assert_eq!(
            client.client.turn_outcome(),
            Some(aj_wire::TurnOutcome::Waiting)
        );
        client.client.acknowledge_turn_outcome();
        assert_terminal_status(client, false, "idle");
    }
    fixture.shutdown().await;
}

#[tokio::test]
async fn terminal_status_does_not_announce_completion_during_attach() {
    let mut bash = BashGate::new().await;
    let fixture = Fixture::new(vec![
        calling(
            "",
            "held",
            "bash",
            serde_json::json!({
                "command": bash.command(), "description": "hold the turn open",
            }),
        ),
        finalized_text_message("done"),
    ])
    .await;
    let session = fixture.create().await;
    let mut observer = fixture.oracle(&session).await;
    observer.finish_idle_attach().await;
    fixture.prompt(&session, "run").await;
    bash.wait_until_blocked().await;
    let mut stream = fixture
        .host
        .attach(&[AttachRequest {
            session: session.clone(),
            cursor: None,
        }])
        .await
        .unwrap();
    let opening = bounded("opening state", stream.recv()).await.unwrap();
    assert!(matches!(
        opening,
        Frame::State {
            opens_block: true,
            working: true,
            ..
        }
    ));
    // The capacity-one block channel holds projection behind this snapshot.
    // Complete Main before draining the block, forcing its post-CaughtUp repair.
    bash.release().await;
    finish_status_turn(&mut observer).await;
    let mut client = SessionClient::new(session);
    let mut chat = ChatState::new(settings());
    let _ = client.apply(&mut chat, opening);
    let mut caught_up = false;
    bounded("post-block idle repair", async {
        loop {
            let frame = stream.recv().await.unwrap();
            caught_up |= matches!(frame, Frame::CaughtUp { .. });
            let repaired = matches!(
                frame,
                Frame::State {
                    opens_block: false,
                    working: false,
                    turn_outcome: Some(aj_wire::TurnOutcome::Completed),
                    ..
                }
            );
            let _ = client.apply(&mut chat, frame);
            assert_eq!(
                client.turn_outcome(),
                None,
                "catch-up is not fresh completion"
            );
            if repaired {
                assert!(caught_up);
                break;
            }
        }
    })
    .await;
    fixture.shutdown().await;
}

#[tokio::test]
async fn terminal_status_is_idle_when_cancelled_before_provider_output() {
    use aj_models::scripted::ProviderScript;
    use aj_models::streaming::{AssistantMessageEvent, ErrorReason};

    // The runtime opens an empty assistant slot before invoking the provider.
    // Cancellation must finish without waiting for any provider output.
    let provider = Arc::new(
        ScriptedProvider::new(vec![ProviderScript::new().push(
            DEADLINE * 3,
            AssistantMessageEvent::Start {
                partial: finalized_text_message(""),
            },
        )])
        .on_exhausted(ExhaustedBehavior::Panic),
    );
    let fixture = Fixture::with_provider(provider).await;
    let session = fixture.create().await;
    let mut local = fixture.oracle(&session).await;
    let mut remote = fixture.remote(&session).await;
    local.finish_idle_attach().await;
    remote.finish_idle_attach().await;
    fixture.prompt(&session, "run").await;
    for client in [&mut local, &mut remote] {
        client
            .pump_until("Main starts", |frame| {
                matches!(frame,
                    Frame::Event { event, .. } if matches!(event.known(),
                        Some(AgentEvent::AgentStart { agent_id: AgentId::Main, .. }))
                )
            })
            .await;
    }
    fixture
        .client
        .command(&session, &RemoteCommand::Cancel(CancelRequest::default()))
        .await
        .expect("cancel accepted");
    for client in [&mut local, &mut remote] {
        let frames = finish_status_turn(client).await;
        for frame in frames {
            if let Frame::Event { event, .. } = frame
                && let Some(AgentEvent::MessageUpdate { event, .. }) = event.known()
            {
                // The runtime synthesizes an aborted terminal update even
                // when the provider has not published anything.
                assert!(matches!(
                    event,
                    AssistantMessageEvent::Error {
                        reason: ErrorReason::Aborted,
                        ..
                    }
                ));
            }
        }
        assert_eq!(
            client.client.turn_outcome(),
            Some(aj_wire::TurnOutcome::Cancelled)
        );
        assert_terminal_status(client, false, "idle");
    }
    fixture.shutdown().await;
}

#[tokio::test]
async fn directory_stays_working_while_main_yields_to_background_work() {
    let mut bash = BashGate::new().await;
    let fixture = Fixture::new(vec![
        calling(
            "",
            "background",
            "bash",
            serde_json::json!({
                "command": bash.command(),
                "description": "wait for release",
                "run_in_background": true
            }),
        ),
        calling("", "wait", "wait", serde_json::json!({})),
        finalized_text_message("background work finished"),
    ])
    .await;
    let session = fixture.create().await;
    let mut local = fixture.oracle(&session).await;
    let mut remote = fixture.remote(&session).await;
    local.finish_idle_attach().await;
    remote.finish_idle_attach().await;
    fixture.prompt(&session, "start background work").await;
    bash.wait_until_blocked().await;
    for client in [&mut local, &mut remote] {
        client
            .pump_until("Main yielded", |frame| {
                matches!(
                    frame,
                    Frame::State {
                        opens_block: false,
                        working: false,
                        ..
                    }
                )
            })
            .await;
        assert!(
            !client.client.working(),
            "Main's turn state stays independent"
        );
        assert!(
            client
                .chat
                .tasks()
                .values()
                .any(|task| task.status == aj_agent::tool::TaskStatus::Running)
        );
        assert!(client.transport.row(&session).await.working);
        assert_eq!(
            client.client.turn_outcome(),
            Some(aj_wire::TurnOutcome::Waiting)
        );
        assert_terminal_status(client, true, "working");
        client
            .pump_until("session-wide working list", |frame| {
                matches!(frame,
                    Frame::List { sessions, .. } if sessions.iter().any(|row|
                        row.id == session && row.working)
                )
            })
            .await;
    }
    bash.release().await;
    for client in [&mut local, &mut remote] {
        client
            .pump_until("automatic wake", |frame| {
                matches!(frame,
                    Frame::Event { event, .. } if matches!(event.known(),
                        Some(AgentEvent::AgentStart { agent_id: AgentId::Main, .. }))
                )
            })
            .await;
        finish_status_turn(client).await;
        client
            .pump_until("session-wide idle list", |frame| {
                matches!(frame,
                    Frame::List { sessions, .. } if sessions.iter().any(|row|
                        row.id == session && !row.working)
                )
            })
            .await;
        assert!(!client.transport.row(&session).await.working);
        assert_eq!(
            client.client.turn_outcome(),
            Some(aj_wire::TurnOutcome::Completed)
        );
        assert_terminal_status(client, false, "done");
        assert!(
            client
                .chat
                .tasks()
                .values()
                .all(|task| task.status != aj_agent::tool::TaskStatus::Running)
        );
    }
    fixture.shutdown().await;
}

impl BashGate {
    async fn new() -> Self {
        Self {
            listener: tokio::net::TcpListener::bind(addr("127.0.0.1:0"))
                .await
                .expect("bind the Bash gate"),
            process: None,
        }
    }

    fn command(&self) -> String {
        let port = self.listener.local_addr().expect("gate address").port();
        format!("IFS= read -r release < /dev/tcp/127.0.0.1/{port}")
    }

    async fn wait_until_blocked(&mut self) {
        let (process, _) = bounded("Bash to reach its gate", self.listener.accept())
            .await
            .expect("accept the Bash process");
        self.process = Some(process);
    }

    async fn release(mut self) {
        use tokio::io::AsyncWriteExt;

        bounded(
            "release Bash",
            self.process
                .as_mut()
                .expect("Bash reached its gate")
                .write_all(b"release\n"),
        )
        .await
        .expect("release the Bash process");
    }
}

// The parent cannot infer again until Bash is released, so the second
// call belongs to the child. The test owns its generated stream so it can
// hold or finish the report independently of scheduler timing.
struct HeldChildProvider {
    inner: Arc<ScriptedProvider>,
    calls: AtomicUsize,
    child: StdMutex<Option<tokio::sync::oneshot::Sender<HeldInference>>>,
}

struct HeldInference {
    source: AssistantMessageEventStream,
    output: AssistantMessageEventStream,
}

impl Drop for HeldInference {
    fn drop(&mut self) {
        // A failed assertion must not leave the child's consumer waiting.
        self.output.end();
    }
}

impl HeldChildProvider {
    fn new(
        script: Vec<AssistantMessage>,
    ) -> (Arc<Self>, tokio::sync::oneshot::Receiver<HeldInference>) {
        let (child, received) = tokio::sync::oneshot::channel();
        (
            Arc::new(Self {
                inner: scripted(script, 1, Duration::ZERO),
                calls: AtomicUsize::new(0),
                child: StdMutex::new(Some(child)),
            }),
            received,
        )
    }
}

impl Provider for HeldChildProvider {
    fn stream(
        &self,
        model: &ModelInfo,
        context: &Context,
        options: &StreamOptions,
    ) -> AssistantMessageEventStream {
        let source = self.inner.stream(model, context, options);
        if self.calls.fetch_add(1, Ordering::SeqCst) != 1 {
            return source;
        }
        let output = AssistantMessageEventStream::new();
        let held = HeldInference {
            source,
            output: output.clone(),
        };
        assert!(
            self.child
                .lock()
                .expect("child sender mutex")
                .take()
                .expect("one child inference")
                .send(held)
                .is_ok(),
            "the test is waiting for the child inference",
        );
        output
    }

    fn stream_simple(
        &self,
        model: &ModelInfo,
        context: &Context,
        options: &SimpleStreamOptions,
    ) -> AssistantMessageEventStream {
        self.stream(model, context, &options.base)
    }
}

/// A turn that spawns a background sub-agent alongside a gated foreground
/// Bash command. The child can conclude while the parent stays blocked, so
/// its lifecycle tail appends no further durable entries.
fn running_tool_and_sub_turn(report: &str, command: &str) -> Vec<AssistantMessage> {
    let mut both = calling(
        "kicking that off",
        "call-sub",
        "agent",
        serde_json::json!({"task": "look into it", "run_in_background": true}),
    );
    both.content.push(AssistantContent::ToolCall(ToolCall {
        is_raw: false,
        id: "call-slow".to_string(),
        name: "bash".to_string(),
        arguments: serde_json::json!({"command": command,
                                      "description": "slow"}),
    }));
    vec![
        both,
        // Whoever asks next, which is the sub-agent.
        finalized_text_message(report),
        finalized_text_message("both of those are done"),
        // The background sub's task notification wakes the parent, which runs
        // one more inference to acknowledge it.
        finalized_text_message("noted, thanks"),
    ]
}

/// A turn that starts a background command and keeps it running, so the task
/// table has a live row in it.
fn background_task_turn() -> Vec<AssistantMessage> {
    vec![
        calling(
            "backgrounding it",
            "call-bash",
            "bash",
            serde_json::json!({"command": "sleep 30", "run_in_background": true,
                               "description": "sleep"}),
        ),
        finalized_text_message("started it"),
    ]
}

/// A host over a temp store, served on a loopback port, plus a client for it.
struct Fixture {
    /// Declared first, so it runs while the store is still there.
    _tasks: aj_app::test_support::RecordedTasks,
    _dir: TempDir,
    host: SessionHost,
    server: RemoteServer,
    client: RemoteClient,
    /// The config the host's sessions read, and the layers a persisting
    /// settings change would write. A session-only change must touch neither.
    config: Arc<StdMutex<Config>>,
    layers: Arc<StdMutex<ConfigLayers>>,
}

impl Fixture {
    async fn new(messages: Vec<AssistantMessage>) -> Self {
        Self::with_provider(scripted(messages, 0, Duration::ZERO)).await
    }

    async fn with_provider(provider: Arc<ScriptedProvider>) -> Self {
        Self::build(provider, IdentityGate::local(), Duration::from_secs(30)).await
    }

    async fn with_gate(
        gate: IdentityGate,
        messages: Vec<AssistantMessage>,
    ) -> (Self, Arc<InferenceObservation>) {
        let (provider, observation) = observed_scripted(messages);
        (
            Self::build(provider, gate, Duration::from_secs(30)).await,
            observation,
        )
    }

    async fn build(provider: Arc<dyn Provider>, gate: IdentityGate, heartbeat: Duration) -> Self {
        let dir = TempDir::new().expect("tempdir");
        let handles = HostHandles::new(&dir);
        let host = scripted_host(&dir, provider, handles.clone(), None);
        let server = RemoteServer::bind_with(host.clone(), addr("127.0.0.1:0"), gate, heartbeat)
            .await
            .expect("bind a loopback control port");
        let client = RemoteClient::new(&server.url()).expect("client");
        Self {
            _tasks: aj_app::test_support::RecordedTasks(ProjectSessions::new(
                dir.path().join("sessions"),
            )),
            _dir: dir,
            host,
            server,
            client,
            config: handles.config,
            layers: handles.layers,
        }
    }

    /// A second client against the same server, for tests with two peers.
    fn client(&self) -> RemoteClient {
        self.client.clone()
    }

    /// A second host and server over the *same* session store, for the
    /// single-writer conflict. It shares nothing else: its own config, its own
    /// catalog, its own port.
    async fn rival(&self) -> (SessionHost, RemoteServer, RemoteClient) {
        let host = scripted_host(
            &self._dir,
            scripted(Vec::new(), 0, Duration::ZERO),
            HostHandles::new(&self._dir),
            None,
        );
        let server = RemoteServer::bind_with(
            host.clone(),
            addr("127.0.0.1:0"),
            IdentityGate::local(),
            Duration::from_secs(30),
        )
        .await
        .expect("bind a second loopback control port");
        let client = RemoteClient::new(&server.url()).expect("client");
        (host, server, client)
    }

    /// Create a session over the wire, which is the only way a fresh host is
    /// reachable at all.
    async fn create(&self) -> String {
        self.client
            .create_session(CreateSessionRequest::default())
            .await
            .expect("create a session")
            .id
    }

    async fn prompt(&self, session: &str, text: &str) {
        let outcome = self
            .client
            .command(
                session,
                &RemoteCommand::Prompt(PromptRequest {
                    agent: None,
                    input: PromptInput::Text {
                        text: text.to_string(),
                    },
                }),
            )
            .await
            .expect("prompt accepted");
        assert!(matches!(outcome, CommandOutcome::Accepted));
    }

    /// Apply one settings change over the wire.
    async fn settings(&self, session: &str, change: SessionSettings) -> Result<(), RemoteError> {
        self.client
            .command(
                session,
                &RemoteCommand::Settings(SettingsRequest {
                    persist: Default::default(),
                    agent: None,
                    change,
                }),
            )
            .await
            .map(|_| ())
    }

    /// The client folded in process: the oracle every HTTP client is compared
    /// against.
    async fn oracle(&self, session: &str) -> Attached {
        Attached::attach(Transport::Local(self.host.clone()), session).await
    }

    /// A client folded through the real HTTP stack.
    async fn remote(&self, session: &str) -> Attached {
        Attached::attach(Transport::Remote(self.client()), session).await
    }

    /// The host's whole configuration, rendered so that a change to any key
    /// shows up in a comparison.
    fn config_snapshot(&self) -> String {
        let config = self.config.lock().expect("config mutex poisoned");
        let layers = self.layers.lock().expect("layers mutex poisoned");
        format!("{config:?}|{:?}|{:?}", layers.user, layers.project)
    }

    async fn shutdown(self) {
        // Host first: an attached stream ends when the host closes it.
        self.host.shutdown().await;
        self.server.shutdown().await;
    }
}

// ---------------------------------------------------------------------------
// A transport-neutral attached client, for the equivalence harness
// ---------------------------------------------------------------------------

/// How one client reaches the host: in process, or over HTTP.
///
/// Both arms carry the attach path and the session row a settling client
/// reads, which is what lets one fold run against either transport and be
/// compared against the other.
enum Transport {
    Local(SessionHost),
    Remote(RemoteClient),
}

impl Transport {
    async fn attach(&self, session: &str, cursor: Option<Cursor>) -> Source {
        let requests = vec![AttachRequest {
            session: session.to_string(),
            cursor,
        }];
        match self {
            Self::Local(host) => Source::Local(host.attach(&requests).await.expect("attach")),
            Self::Remote(client) => {
                Source::Remote(client.events(&requests).await.expect("attach over http"))
            }
        }
    }

    /// The host's own row for `session`.
    ///
    /// One read, so `working` and `last_seq` answer about the same moment: a
    /// settling client compares the two against each other, and two reads
    /// could pair an idle flag with a position from before the turn ended.
    async fn row(&self, session: &str) -> SessionSummary {
        let list = match self {
            Self::Local(host) => host.sessions().await.expect("the sessions read"),
            Self::Remote(client) => client.sessions().await.expect("the sessions read"),
        };
        list.sessions
            .into_iter()
            .find(|entry| entry.id == session)
            .unwrap_or_else(|| panic!("the host lists {session}"))
    }
}

/// One client's frame source.
enum Source {
    Local(Attachment),
    Remote(RemoteEvents),
    /// The stream was cut and not yet replaced.
    Cut,
}

impl Source {
    async fn recv(&mut self) -> Option<Frame> {
        match self {
            Self::Local(attachment) => attachment.recv().await,
            Self::Remote(events) => match events.recv().await {
                Some(Ok(frame)) => Some(frame),
                Some(Err(err)) => panic!("the event stream failed: {err}"),
                None => None,
            },
            Self::Cut => None,
        }
    }
}

/// One attached client: the real fold, the chat model it folds into, and the
/// transport that feeds it.
struct Attached {
    transport: Transport,
    source: Source,
    client: SessionClient,
    chat: ChatState,
    /// The highest durable position this client has been handed, which is what
    /// [`Self::settle`] compares against the host's own published mark.
    ///
    /// Counted here rather than read off the fold, because the fold's cursor
    /// deliberately lags what it applied by one durable frame: an entry's
    /// trailing untagged events may still be in flight, so the client claims
    /// only the entry before it (see `SessionClient::cursor`). That lag is
    /// right for the offer a re-attach makes and wrong for the question this
    /// asks, which is whether everything the host published has arrived.
    delivered: Option<u64>,
}

impl Attached {
    /// Attach with no cursor and apply the whole block.
    async fn attach(transport: Transport, session: &str) -> Self {
        let source = transport.attach(session, None).await;
        let mut this = Self {
            transport,
            source,
            client: SessionClient::new(session.to_string()),
            chat: ChatState::new(aj_agent::events::AgentSettings {
                context_window: 200_000,
                ..settings()
            }),
            delivered: None,
        };
        this.apply_block().await;
        this
    }

    /// Re-attach offering the cursor this client committed.
    async fn reattach(&mut self) -> Vec<Frame> {
        let cursor = self.client.cursor();
        self.reattach_at(cursor).await
    }

    /// Re-attach offering `cursor`, whatever the fold would have offered.
    async fn reattach_at(&mut self, cursor: Option<Cursor>) -> Vec<Frame> {
        // The old stream goes first, so a client never holds two.
        self.source = Source::Cut;
        let session = self.client.session().to_string();
        self.source = self.transport.attach(&session, cursor).await;
        // The block that follows re-delivers from the offered cursor, so what
        // was delivered before it says nothing about where this client is now.
        self.delivered = None;
        self.apply_block().await
    }

    /// Drop the stream without telling the host, as a lost connection does.
    fn cut(&mut self) {
        self.source = Source::Cut;
    }

    /// Apply frames through the block's `caught_up`, returning them.
    async fn apply_block(&mut self) -> Vec<Frame> {
        self.pump_until("caught_up", |frame| matches!(frame, Frame::CaughtUp { .. }))
            .await
    }

    /// Fold frames until `done` accepts one, that frame included.
    async fn pump_until(&mut self, what: &str, mut done: impl FnMut(&Frame) -> bool) -> Vec<Frame> {
        let mut seen = Vec::new();
        loop {
            let Some(frame) = bounded(what, self.source.recv()).await else {
                panic!("the stream closed before {what}");
            };
            let stop = done(&frame);
            seen.push(frame.clone());
            self.apply(frame);
            if stop {
                return seen;
            }
        }
    }

    /// The cell this client shows for the main agent's call `call_id`.
    fn shown_tool(&self, call_id: &str) -> &aj_app::chat::ToolEntry {
        let rows = self.chat.transcript(AgentId::Main).map(|t| t.entries());
        let mut cells = rows
            .into_iter()
            .flatten()
            .filter_map(|row| match &row.kind {
                aj_app::chat::EntryKind::Tool(cell) if cell.call_id == call_id => Some(cell),
                _ => None,
            });
        cells.next().expect("a cell for the call")
    }

    /// Finish an idle attachment, including lifecycle repairs after caught_up.
    /// The initial list is read from the live queue only after the entire block
    /// producer has finished. Use this only on quiescent, list-enabled fixtures,
    /// not as a turn-completion fence for an attach during running work.
    async fn finish_idle_attach(&mut self) {
        self.pump_until("the directory after the attach tail", |frame| {
            matches!(frame, Frame::List { .. })
        })
        .await;
    }

    /// Fold a generated cut's frames, stopping at an isolated turn's live idle
    /// state if coalescing made this run shorter than the calibration.
    async fn pump_frames(&mut self, count: usize) -> usize {
        for folded in 0..count {
            let frame = bounded("a cut frame or the end of its turn", self.source.recv())
                .await
                .expect("the cut stream must not end before the turn");
            let ended = matches!(
                frame,
                Frame::State {
                    opens_block: false,
                    working: false,
                    ..
                }
            );
            self.apply(frame);
            if ended {
                return folded + 1;
            }
        }
        count
    }

    /// Fold until the client has caught up with the host, then hold one quiet
    /// gap for the tail, so a comparison never races the end of a turn.
    ///
    /// The exit condition is the contract rather than a beat. One `sessions()`
    /// read gives a coherent pair (see [`Transport::row`]), and the client has
    /// caught up when that row says the session is idle and everything the
    /// host published on the way there has been delivered here (see
    /// [`Self::delivered`]). Both halves are needed: the flag says the host
    /// stopped working, the position says this client heard about it.
    ///
    /// The host's own row is the authority for "idle", not the fold's
    /// `working` flag. The `state` frame that would set that flag is lossy,
    /// and one published while this client's attach block was still being
    /// written is dropped rather than queued, so a client that
    /// attached just before a short turn may never be told the turn ran at
    /// all.
    ///
    /// The quiet gap comes after, as a guard and not as the exit: the last
    /// things a turn produces are reliable transients that no cursor covers
    /// (the `AgentEnd` that clears the main agent's running mark, the `state`
    /// frame behind it), and they are published after the durable position
    /// this waits on.
    ///
    /// A stream that ends here is a failure, never a settled client: an
    /// evicted or dropped client would otherwise read as a converged one and
    /// poison every assertion after it.
    async fn settle(&mut self) {
        self.settle_when(|row| !row.working).await;
    }

    /// Catch up while a quiet background task keeps the directory busy.
    /// The caller must first observe the main turn's live terminal state after
    /// a completed attachment, or attach after that turn ended. No new main
    /// turn may start during this wait. Unlike `settle`, this cannot tolerate a
    /// main state dropped during attachment.
    async fn settle_main_idle(&mut self) {
        assert!(!self.client.working(), "the main turn has ended");
        self.settle_when(|_| true).await;
    }

    async fn settle_when(&mut self, idle: impl Fn(&SessionSummary) -> bool) {
        let session = self.client.session().to_string();
        // What the deadline should say if it fires, rewritten on every read so
        // the panic names the half that never arrived rather than the wait.
        let mut waiting_for = "the first sessions read".to_string();
        let caught_up = tokio::time::timeout(DEADLINE, async {
            loop {
                let row = self.transport.row(&session).await;
                // A row with no durable position has none to reach: nothing
                // the host published is outstanding by definition.
                let target = row.last_seq.unwrap_or(0);
                let here = self.delivered.unwrap_or(0);
                if idle(&row) && here >= target {
                    return;
                }
                waiting_for = match !idle(&row) {
                    true => format!("the turn to end, delivered {here} of {target}"),
                    false => format!("the rest of the turn, delivered {here} of {target}"),
                };
                self.fold_one("the turn to end").await;
            }
        })
        .await;
        assert!(
            caught_up.is_ok(),
            "timed out after {DEADLINE:?} of real time waiting for {waiting_for}: the host and \
             this client never agreed the turn was over. This load-sensitive integration phase \
             may reflect scheduler starvation as well as a protocol stall",
        );

        let tail = tokio::time::timeout(DEADLINE, async {
            while self.fold_one("the tail of the turn").await {}
        })
        .await;
        assert!(
            tail.is_ok(),
            "timed out after {DEADLINE:?} of real time waiting for the stream to go quiet after \
             the turn. This load-sensitive integration phase may reflect scheduler starvation \
             as well as a protocol stall",
        );
    }

    /// Fold one frame if one arrives within [`QUIET`], answering whether it
    /// did.
    ///
    /// A stream that ends under a settling client is a failure and says so:
    /// an evicted or dropped client would otherwise read as a settled one.
    /// `what` is what the caller was waiting for when the stream went.
    async fn fold_one(&mut self, what: &str) -> bool {
        match tokio::time::timeout(QUIET, self.source.recv()).await {
            Ok(Some(frame)) => {
                self.apply(frame);
                true
            }
            Ok(None) => {
                panic!("the stream ended while the client was settling, waiting for {what}")
            }
            Err(_) => false,
        }
    }

    fn apply(&mut self, frame: Frame) {
        match &frame {
            // A block delivers whole and says so at its own mark.
            Frame::CaughtUp { last_seq, .. } => self.delivered = Some(*last_seq),
            Frame::Entries { .. } => self.delivered = frame.durable_seq().or(self.delivered),
            _ => {}
        }
        let _ = self.client.apply(&mut self.chat, frame);
    }

    fn canonical(&self) -> CanonicalState {
        CanonicalState::of(&self.chat, &self.client)
    }

    fn convergent(&self) -> ConvergentState {
        self.canonical().convergent()
    }
}

/// The two folds landed in the same place on the full canonical form, with
/// no dangling ids on either.
///
/// The tier for a client that saw every frame: nothing is masked, so a
/// transient the other fold holds is a difference like any other.
#[track_caller]
fn assert_converged(remote: &Attached, oracle: &Attached, context: &str) {
    assert_canonical_eq(&remote.canonical(), &oracle.canonical(), context);
    assert_no_dangling(&remote.chat);
    assert_no_dangling(&oracle.chat);
}

/// The two folds landed in the same place on the canonical form's
/// convergent tier, with no dangling ids on either.
///
/// The tier for a client whose connection died: a reliable-transient frame
/// published while it was away is not replayable, so both sides
/// are compared with those artifacts masked out. Everything a backfill
/// regenerates is still compared, dangling ids included.
#[track_caller]
fn assert_converged_across_a_cut(remote: &Attached, oracle: &Attached, context: &str) {
    assert_convergent_eq(&remote.convergent(), &oracle.convergent(), context);
    assert_no_dangling(&remote.chat);
    assert_no_dangling(&oracle.chat);
}

/// The tools the main transcript's cells name, in order.
fn main_tools(state: &CanonicalState) -> Vec<String> {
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

/// The text of every finalized assistant row in the main transcript, in
/// order, with each row's content blocks joined.
fn assistant_texts(state: &CanonicalState) -> Vec<String> {
    state
        .agent(AgentId::Main)
        .expect("a main transcript")
        .entries
        .iter()
        .filter_map(|entry| match entry {
            CanonicalEntry::Assistant {
                finalized: true,
                message,
                ..
            } => Some(
                message["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|block| block["text"].as_str())
                    .collect::<Vec<_>>()
                    .join(""),
            ),
            _ => None,
        })
        .collect()
}

/// The arguments of every still-running cell in the main transcript that names
/// `call_id`.
///
/// A list rather than a lookup, so a second cell for the same call shows up as
/// a second element instead of hiding behind the first.
fn running_cells(state: &CanonicalState, call_id: &str) -> Vec<serde_json::Value> {
    state
        .agent(AgentId::Main)
        .expect("a main transcript")
        .entries
        .iter()
        .filter_map(|entry| match entry {
            CanonicalEntry::Tool {
                call_id: id,
                status: aj_app::chat::ToolStatus::Running,
                args,
                ..
            } if id == call_id => Some(args.clone()),
            _ => None,
        })
        .collect()
}

/// The `(status, finished)` of sub-agent `child`'s box in its parent's
/// transcript.
fn sub_box(state: &CanonicalState, child: usize) -> (SubAgentStatus, bool) {
    let located = state.sub_boxes.get(&child).expect("the box is located");
    let index = located.index.expect("the box's entry resolves");
    let entry = &state
        .agent(located.agent)
        .expect("the box's transcript")
        .entries[index];
    match entry {
        CanonicalEntry::SubAgent {
            status, finished, ..
        } => (*status, *finished),
        other => panic!("expected a sub-agent box, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// The handshake, creation, and the reads
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hello_reports_the_protocol_the_working_directory_and_the_name() {
    let fixture = Fixture::new(Vec::new()).await;

    let hello = fixture.client.hello().await.expect("hello");

    assert_eq!(hello.protocol, PROTOCOL_VERSION);
    assert!(!hello.host_id.is_empty(), "a host names its store");
    assert_eq!(hello.app_version, aj_app::VERSION);
    assert!(
        hello.working_directory.is_some(),
        "a host serves one working directory",
    );
    let stated = fixture.host.hello().name;
    assert!(
        stated.is_some(),
        "a host given no name derives one, or the reading below measures nothing",
    );
    assert_eq!(
        hello.name, stated,
        "and a client reads the name the host states for itself",
    );
    fixture.shutdown().await;
}

/// Shared headless/interactive teardown stops the listener before it waits on
/// host work. A command parked on a held log keeps that ordering observable
/// instead of letting both phases finish in one scheduler tick.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn frontend_shutdown_stops_accepting_before_host_teardown_finishes() {
    let fixture = Fixture::new(Vec::new()).await;
    let session = fixture.create().await;
    let _attached = fixture.remote(&session).await;
    let log = fixture
        .host
        .local_handles(&session)
        .await
        .expect("live session")
        .log;
    let held = log.lock().await;
    // The driver runs commands in turn, so its teardown waits behind this
    // one, which waits for the log.
    let (command_host, command_session) = (fixture.host.clone(), session.clone());
    let parked = tokio::spawn(async move {
        let change = Command::Env {
            key: "PARKED".to_string(),
            value: Some("1".to_string()),
        };
        command_host.command(&command_session, change).await
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!parked.is_finished(), "the command is parked on the log");
    let address = fixture.server.local_addr();
    let Fixture {
        _dir,
        host,
        server,
        client: _,
        config: _,
        layers: _,
        // Bound last, so it is dropped before the directory.
        _tasks,
    } = fixture;
    let shutdown_host = host.clone();
    let shutdown = tokio::spawn(async move {
        crate::serve::shutdown_server(server, &shutdown_host).await;
    });

    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            match tokio::net::TcpStream::connect(address).await {
                Ok(stream) => drop(stream),
                Err(_) => return,
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the listener stops while host teardown is still blocked");
    assert!(
        !shutdown.is_finished(),
        "the held log keeps host teardown behind the listener stop"
    );

    drop(held);
    bounded("the parked command", parked)
        .await
        .expect("command task")
        .expect("the command finished before teardown");
    bounded("frontend shutdown", shutdown)
        .await
        .expect("shutdown task");
    drop(_dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: remote catch-up quiet window"
)]
async fn creation_applies_settings_and_runs_a_first_prompt() {
    let fixture = Fixture::new(vec![finalized_text_message("hello from the script")]).await;

    let session = fixture
        .client
        .create_session(CreateSessionRequest {
            settings: Some(SessionSettings {
                model: Some(ModelSelection {
                    api: "scripted".to_string(),
                    url: None,
                    name: "scripted".to_string(),
                }),
                speed: Some("fast".to_string()),
                ..SessionSettings::default()
            }),
            prompt: Some(PromptInput::Text {
                text: "say hello".to_string(),
            }),
            tag: None,
            host: None,
            env: None,
        })
        .await
        .expect("create with settings and a prompt")
        .id;

    let mut remote = fixture.remote(&session).await;
    remote.settle().await;

    assert_eq!(
        remote
            .client
            .settings()
            .map(|settings| settings.speed.clone()),
        Some("fast".to_string()),
        "the creator's settings are the session's settings",
    );
    assert_eq!(
        assistant_texts(&remote.canonical()),
        vec!["hello from the script".to_string()],
        "the first prompt ran its turn",
    );
    let list = fixture.client.sessions().await.expect("the sessions read");
    let summary = list
        .sessions
        .iter()
        .find(|entry| entry.id == session)
        .expect("the created session is in the directory");
    assert!(summary.live, "a session this host holds is live");
    assert!(
        summary.last_seq.is_some_and(|seq| seq > 0),
        "the turn wrote log entries",
    );
    fixture.shutdown().await;
}

/// A create may name the host it is for, and a host serves exactly one
/// working directory: an absent field and this host's own id are
/// both a create for here, and any other host's id is refused rather than
/// served on its behalf.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_create_naming_another_host_is_refused() {
    let fixture = Fixture::new(Vec::new()).await;
    let own = fixture.host.hello().host_id;

    let anywhere = fixture
        .client
        .create_session(CreateSessionRequest::default())
        .await
        .expect("a create naming no host is a create for here");
    let here = fixture
        .client
        .create_session(CreateSessionRequest {
            host: Some(own.clone()),
            ..CreateSessionRequest::default()
        })
        .await
        .expect("and so is one naming this host");
    let elsewhere = fixture
        .client
        .create_session(CreateSessionRequest {
            host: Some("0123456789abcdef".to_string()),
            ..CreateSessionRequest::default()
        })
        .await;

    // The store is where the harm would land, so it is read first: a host that
    // served the create would have minted a third session in its own working
    // directory on another host's behalf.
    let mut minted = fixture
        .host
        .sessions()
        .await
        .expect("the host's directory")
        .sessions
        .into_iter()
        .map(|row| row.id)
        .collect::<Vec<_>>();
    minted.sort();
    let mut expected = vec![anywhere.id, here.id];
    expected.sort();
    assert_eq!(
        minted, expected,
        "only the creates for this host minted a session",
    );

    let err = elsewhere.expect_err("a host cannot create in another host's working directory");
    assert_eq!(err.status(), Some(StatusCode::CONFLICT), "got {err:?}");
    assert_eq!(
        err.code(),
        Some("unsupported"),
        "a well-formed request this host cannot serve, which the same request \
         against the named host could",
    );
    assert!(
        err.to_string().contains(&own),
        "the refusal names the host that answered: {err}",
    );

    fixture.shutdown().await;
}

/// Both arms of the control seam apply that same rule, so a caller that names a
/// host is written once and runs in either mode.
///
/// The in-process arm has no HTTP route to enforce it and no reason to be more
/// permissive: a host serves one working directory whether it is reached across
/// a connection or from inside this process.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn both_control_arms_refuse_a_create_meant_for_another_host() {
    let fixture = Fixture::new(Vec::new()).await;
    let own = fixture.host.hello().host_id;
    let elsewhere = "0123456789abcdef";

    let mut here = Vec::new();
    for control in [
        Control::local(fixture.host.clone()),
        Control::remote(fixture.client()),
    ] {
        here.push(
            control
                .create(Some(own.clone()), None, None, None, None)
                .await
                .expect("this host's own id is a create for here"),
        );
        let err = control
            .create(Some(elsewhere.to_string()), None, None, None, None)
            .await
            .expect_err("another host's id is not this host's to serve");
        let refusal = err.to_string();
        assert!(
            refusal.contains(&own) && refusal.contains(elsewhere),
            "the refusal names both the host that answered and the one asked for: {refusal}",
        );
    }

    // The store is where a create either happened or did not, so it is what the
    // count is read from rather than the answers above.
    let minted = fixture
        .host
        .sessions()
        .await
        .expect("the host's directory")
        .sessions
        .len();
    assert_eq!(
        minted,
        here.len(),
        "only the creates for this host minted a session",
    );

    fixture.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn control_create_defaults_unstated_thinking_against_the_selected_model() {
    let dir = TempDir::new().expect("tempdir");
    let handles = HostHandles::new(&dir);
    let mut base = snapshot(scripted(Vec::new(), 0, Duration::ZERO));
    base.main.thinking = Some(aj_models::ThinkingConfig::XHigh);
    assert_eq!(base.main.thinking, Some(aj_models::ThinkingConfig::XHigh));
    assert_eq!(
        aj_models::registry::supported_thinking_levels(&base.main.model_info),
        vec![aj_models::types::ThinkingLevel::Off],
        "the selected scripted model accepts only the off default",
    );

    let host = scripted_host_with_run_config(&dir, base, handles, None);
    let server = RemoteServer::bind(host.clone(), addr("127.0.0.1:0"), IdentityGate::local())
        .await
        .expect("bind a loopback control port");
    let control = Control::remote(RemoteClient::new(&server.url()).expect("client"));

    for (case, settings, expected_speed) in [
        ("no creator settings", None, "default"),
        (
            "only an unrelated creator setting",
            Some(SessionSettings {
                speed: Some("fast".into()),
                ..SessionSettings::default()
            }),
            "fast",
        ),
    ] {
        let session = control
            .create(None, settings, None, None, None)
            .await
            .unwrap_or_else(|error| panic!("{case} create failed: {error}"));
        let mut stream = control
            .attach_all(&[attach(&session)])
            .await
            .unwrap_or_else(|error| panic!("{case} attach failed: {error}"));
        let state = loop {
            match bounded("the created session's state", stream.recv()).await {
                ControlFrame::Frame(Frame::State {
                    session: framed,
                    settings,
                    ..
                }) if framed == session => break settings,
                ControlFrame::Frame(_) => {}
                ControlFrame::Lost(error) => panic!("{case} stream failed: {error}"),
                ControlFrame::Closed => panic!("{case} stream closed before its state"),
            }
        };
        assert_eq!(
            state.thinking, "off",
            "{case} inherited xhigh instead of the model-aware off default",
        );
        assert_eq!(
            state.speed, expected_speed,
            "{case} lost creator provenance on the unrelated axis",
        );
    }

    host.shutdown().await;
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: remote catch-up quiet window"
)]
async fn control_never_drops_env_from_a_remote_create() {
    let fixture = Fixture::new(vec![
        calling(
            "inspect the session environment",
            "env-call",
            "bash",
            serde_json::json!({
                "command": "printf '%s' \"$AJ_CREATE_ENV\"",
                "description": "observe session env",
            }),
        ),
        finalized_text_message("done"),
    ])
    .await;
    let env = BTreeMap::from([(
        "AJ_CREATE_ENV".to_string(),
        "space = 'quote' \"double\" $literal\nnext".to_string(),
    )]);
    let local = Control::local(fixture.host.clone())
        .create(None, None, None, None, Some(env.clone()))
        .await
        .expect("local control carries session env");
    let remote = Control::remote(fixture.client())
        .create(None, None, None, None, Some(env.clone()))
        .await
        .expect("remote control carries session env");
    let mut attached = fixture.remote(&remote).await;
    fixture.prompt(&remote, "inspect it").await;
    attached
        .pump_until("the bash result", |frame| {
            matches!(frame, Frame::Event { event, .. } if matches!(event.known(),
            Some(AgentEvent::ToolExecutionEnd { call_id, .. }) if call_id == "env-call"))
        })
        .await;
    // The result is the call's cell, as the attached client shows it.
    let shown = attached.shown_tool("env-call");
    let observed = match (&shown.details, shown.status) {
        (
            Some(aj_agent::tool::ToolDetails::Bash {
                stdout, exit_code, ..
            }),
            aj_app::chat::ToolStatus::Done { is_error },
        ) => Some((stdout.as_str(), *exit_code, is_error)),
        _ => None,
    };
    assert_eq!(
        observed,
        Some((env["AJ_CREATE_ENV"].as_str(), Some(0), false)),
        "the actual tool process receives the requested value"
    );
    attached.settle().await;

    let mut expected = vec![(local, Some(env.clone()))];
    for env in [None, Some(BTreeMap::new())] {
        let id = Control::remote(fixture.client())
            .create(None, None, None, None, env.clone())
            .await
            .unwrap();
        expected.push((id, env));
    }
    for (id, env) in expected {
        let handles = fixture.host.local_handles(&id).await.unwrap();
        assert_eq!(handles.log.lock().await.all().session_env(), env.as_ref());
    }
    fixture.host.shutdown().await;
    let persistence = ProjectSessions::new(fixture._dir.path().join("sessions"));
    let log = aj_session::SessionLog::resume(&persistence, &remote)
        .expect("persisted log after the turn");
    assert_eq!(log.all().session_env(), Some(&env));
    fixture.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_create_environment_maps_mint_nothing() {
    let http = reqwest::Client::new();
    let fixture = Fixture::new(Vec::new()).await;
    let persistence = ProjectSessions::new(fixture._dir.path().join("sessions"));
    for env in [
        serde_json::json!({"BAD=KEY": "private-value"}),
        serde_json::json!({"": "private-value"}),
        serde_json::json!({"TOKEN": "private-value\0"}),
    ] {
        let response = http
            .post(format!("{}/v1/sessions", fixture.server.url()))
            .json(&serde_json::json!({"env": env, "prompt": {"text": "must not run"}}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let error: ErrorResponse = response.json().await.unwrap();
        assert_eq!(error.code, "invalid_request");
        assert!(!error.message.contains("private-value"));
        assert!(fixture.host.sessions().await.unwrap().sessions.is_empty());
        assert!(
            persistence.list_sessions().unwrap().is_empty(),
            "refusal left a log"
        );
    }
    let env = BTreeMap::from([("EMPTY".to_string(), String::new())]);
    let id = fixture
        .client
        .create_session(CreateSessionRequest {
            env: Some(env.clone()),
            ..Default::default()
        })
        .await
        .expect("an empty value is valid")
        .id;
    let handles = fixture.host.local_handles(&id).await.unwrap();
    assert_eq!(handles.log.lock().await.all().session_env(), Some(&env));
    fixture.shutdown().await;
}

/// A model change travels as the (api, url, name) triple and is resolved
/// against the host's own catalog, never accepted as a catalog object.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_model_change_resolves_against_the_host_catalog() {
    let fixture = Fixture::new(vec![finalized_text_message("answered")]).await;
    let session = fixture.create().await;
    let mut remote = fixture.remote(&session).await;

    fixture
        .settings(
            &session,
            SessionSettings {
                model: Some(ModelSelection {
                    api: "openai".to_string(),
                    url: None,
                    name: "gpt-catalog".to_string(),
                }),
                ..SessionSettings::default()
            },
        )
        .await
        .expect("a model this host has");

    remote
        .pump_until("the refreshed state frame", |frame| {
            matches!(frame, Frame::State { settings, .. } if settings.model_id == "gpt-catalog")
        })
        .await;
    fixture.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_list_value_the_host_does_not_know_is_refused() {
    let fixture = Fixture::new(Vec::new()).await;
    let response = reqwest::get(format!("{}/v1/events?list=all", fixture.server.url()))
        .await
        .expect("the stream request");
    assert_eq!(
        response.status(),
        StatusCode::BAD_REQUEST,
        "a misspelt opt-out would otherwise be served every directory",
    );
    fixture.shutdown().await;
}

/// A history page reads the same in process and over a connection, for the
/// main agent and, by the `agent` parameter, for a sub-agent.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: remote catch-up quiet window"
)]
async fn history_pages_read_the_same_locally_and_remotely_per_agent() {
    let fixture = Fixture::new(sub_agent_turn()).await;
    let session = fixture.create().await;
    let mut remote = fixture.remote(&session).await;
    fixture.prompt(&session, "delegate").await;
    remote.settle().await;

    let (local, remote) = (
        Control::local(fixture.host.clone()),
        Control::remote(fixture.client()),
    );
    let mut pages = Vec::new();
    let mut agents = vec![AgentId::Main];
    while let Some(agent) = agents.pop() {
        let page = local.history(&session, agent, u64::MAX, 100).await;
        let page = serde_json::to_value(page.expect("local page")).unwrap();
        let over = remote.history(&session, agent, u64::MAX, 100).await;
        assert_eq!(
            page,
            serde_json::to_value(over.expect("remote page")).unwrap()
        );
        assert_eq!(page["start"], 1);
        assert!(
            !page["entries"].as_array().unwrap().is_empty(),
            "{agent:?} {page}"
        );
        pages.push(page.to_string());
        // The main page carries the run of the sub-agent whose page is read
        // next.
        if let Some((_, child)) = pages[0].split_once("\"agent_id\":")
            && pages.len() == 1
        {
            let index = child.split(',').next().unwrap().parse().unwrap();
            agents.push(AgentId::Sub(index));
        }
    }
    assert_eq!(pages.len(), 2);
    // A sub-agent's page carries its run and nothing of the main agent's.
    assert!(
        pages[1].contains("the sub found nothing") && !pages[1].contains("\"thread\":\"user\"")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: remote catch-up quiet window"
)]
async fn the_tree_read_and_the_queue_withdrawal_answer() {
    let fixture = Fixture::new(vec![finalized_text_message("answered")]).await;
    let session = fixture.create().await;
    let mut remote = fixture.remote(&session).await;
    fixture.prompt(&session, "hi").await;
    remote.settle().await;

    let tree = fixture.client.tree(&session).await.expect("the tree read");
    assert!(!tree.segments.is_empty(), "the log has a branch tree");

    // A withdrawal answers with the text it took, which is what makes the
    // client's dequeue gesture work. Staged through the in-process
    // handles, because an idle session runs a prompt instead of queueing it.
    let handles = fixture
        .host
        .local_handles(&session)
        .await
        .expect("live session");
    queue_follow_up(&handles.journal, AgentId::Main, "leftover").await;
    assert!(
        queued_kind(&handles.journal, AgentId::Main).is_some(),
        "the host holds the pending message",
    );

    let response = reqwest::Client::new()
        .post(format!(
            "{}/v1/sessions/{session}/queue",
            fixture.server.url()
        ))
        .json(&serde_json::json!({"op": "clear", "future": true}))
        .send()
        .await
        .expect("queue clear with an unknown field");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(
        queued_kind(&handles.journal, AgentId::Main).is_some(),
        "the queue was cleared before its unknown field was refused",
    );

    let withdrawn = fixture
        .client
        .command(
            &session,
            &RemoteCommand::Queue(QueueRequest {
                op: QueueOperation::Remove,
                agent: None,
            }),
        )
        .await
        .expect("the withdrawal is accepted");
    assert!(
        matches!(&withdrawn, CommandOutcome::Withdrawn(Some(text)) if text.contains("leftover")),
        "got {withdrawn:?}",
    );
    fixture.shutdown().await;
}

/// A task kill is refused before dispatch when its body is malformed, 404s an
/// unknown task, and accepts a blank body. A task path segment that is not an
/// id answers the protocol's error shape.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: remote catch-up quiet window"
)]
async fn the_task_kill_route_refuses_malformed_requests_and_unknown_tasks() {
    let http = reqwest::Client::new();
    let fixture = Fixture::new(background_task_turn()).await;
    let session = fixture.create().await;
    let mut remote = fixture.remote(&session).await;
    remote.finish_idle_attach().await;
    fixture.prompt(&session, "background something").await;
    finish_status_turn(&mut remote).await;
    remote.settle_main_idle().await;

    let task = remote
        .chat
        .tasks()
        .iter()
        .find(|(_, task)| task.status == aj_agent::tool::TaskStatus::Running)
        .map(|(id, _)| *id)
        .expect("a live background task");

    let response = http
        .post(format!(
            "{}/v1/sessions/{session}/tasks/{task}/kill",
            fixture.server.url(),
        ))
        .json(&serde_json::json!({"future": true}))
        .send()
        .await
        .expect("kill with an unknown field");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let error: ErrorResponse = response.json().await.expect("the protocol error");
    assert_eq!(error.code, "invalid_request");
    assert_eq!(error.message, "malformed request body");
    assert_eq!(
        fixture
            .host
            .local_handles(&session)
            .await
            .expect("live session")
            .task_registry
            .status(task),
        Some(aj_agent::tool::TaskStatus::Running),
        "a task-kill body was ignored after dispatch",
    );

    let err = fixture
        .client
        .command(&session, &RemoteCommand::KillTask(9999))
        .await
        .expect_err("killing an unknown task");
    assert_eq!(err.status(), Some(StatusCode::NOT_FOUND));
    assert_eq!(err.code(), Some("unknown_task"));

    let response = http
        .post(format!(
            "{}/v1/sessions/{session}/tasks/{task}/kill",
            fixture.server.url(),
        ))
        .send()
        .await
        .expect("kill with a blank body");
    assert_eq!(
        response.status(),
        StatusCode::ACCEPTED,
        "a blank body is the empty JSON command",
    );

    // A path segment that is not a task id answers the protocol's error
    // shape rather than the framework's own rejection.
    let response = http
        .get(format!(
            "{}/v1/sessions/{session}/tasks/not-a-number/output?offset=0",
            fixture.server.url()
        ))
        .send()
        .await
        .expect("get");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: ErrorResponse = response.json().await.expect("the protocol's error shape");
    assert_eq!(body.code, "invalid_request");
    fixture.shutdown().await;
}

/// A body whose fields are all optional may be sent without one at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_with_no_body_is_accepted() {
    let fixture = Fixture::new(vec![finalized_text_message("answered")]).await;
    let session = fixture.create().await;

    let response = reqwest::Client::new()
        .post(format!(
            "{}/v1/sessions/{session}/cancel",
            fixture.server.url()
        ))
        .send()
        .await
        .expect("post with no body");

    assert_eq!(response.status(), StatusCode::ACCEPTED);
    fixture.shutdown().await;
}

/// The router's current JSON command inventory is spelled out here and each
/// route reaches the same request-context decoder. A missing session makes a
/// decoder bypass observable as a 404, while a tolerant create would mint a
/// session before the test reads the store.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_host_json_command_refuses_unknown_fields_before_dispatch() {
    let http = reqwest::Client::new();
    let fixture = Fixture::new(Vec::new()).await;
    let before = fixture
        .host
        .sessions()
        .await
        .expect("the initial directory")
        .sessions
        .len();
    let base = fixture.server.url();
    let missing = "no-such-session";
    let commands = [
        ("sessions".to_string(), serde_json::json!({"future": true})),
        (
            format!("sessions/{missing}/prompt"),
            serde_json::json!({"text": "do not run", "future": true}),
        ),
        (
            format!("sessions/{missing}/steer"),
            serde_json::json!({"text": "do not queue", "future": true}),
        ),
        (
            format!("sessions/{missing}/cancel"),
            serde_json::json!({"future": true}),
        ),
        (
            format!("sessions/{missing}/queue"),
            serde_json::json!({"op": "clear", "future": true}),
        ),
        (
            format!("sessions/{missing}/compact"),
            serde_json::json!({"future": true}),
        ),
        (
            format!("sessions/{missing}/settings"),
            serde_json::json!({"thinking": "off", "future": true}),
        ),
        (
            format!("sessions/{missing}/tag"),
            serde_json::json!({"tag": "do-not-store", "future": true}),
        ),
        (
            format!("sessions/{missing}/archive"),
            serde_json::json!({"archived": true, "future": true}),
        ),
        (
            format!("sessions/{missing}/head"),
            serde_json::json!({"entry": "not-an-entry", "future": true}),
        ),
        (
            format!("sessions/{missing}/tasks/1/kill"),
            serde_json::json!({"future": true}),
        ),
    ];

    for (route, body) in &commands {
        let response = http
            .post(format!("{base}/v1/{route}"))
            .json(body)
            .send()
            .await
            .unwrap_or_else(|error| panic!("{route} did not answer: {error}"));
        let status = response.status();
        let error: ErrorResponse = response
            .json()
            .await
            .unwrap_or_else(|error| panic!("{route} returned no protocol error: {error}"));
        assert_eq!(status, StatusCode::BAD_REQUEST, "{route}: {error:?}");
        assert_eq!(error.code, "invalid_request", "{route}");
        assert_eq!(error.message, "malformed request body", "{route}");
    }
    assert_eq!(
        fixture
            .host
            .sessions()
            .await
            .expect("the final directory")
            .sessions
            .len(),
        before,
        "an unknown-only create minted a session",
    );

    // The task-kill route is the empty-object JSON command. Other JSON values
    // are malformed rather than alternate spellings of `{}`.
    for body in ["null", "[]", "1"] {
        let response = http
            .post(format!("{base}/v1/sessions/{missing}/tasks/1/kill"))
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body)
            .send()
            .await
            .expect("the empty-object command answers");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{body}");
        let error: ErrorResponse = response.json().await.expect("the protocol error");
        assert_eq!(error.code, "invalid_request", "{body}");
    }

    fixture.shutdown().await;
}

/// Nested request schemas are closed too. The deliberately wrong target and
/// missing session keep these probes effect-free if only a top-level validator
/// survives, while their expected 400 proves the nested decoder ran first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nested_unknown_fields_are_refused_by_real_host_routes() {
    let http = reqwest::Client::new();
    let fixture = Fixture::new(Vec::new()).await;
    let base = fixture.server.url();
    let missing = "no-such-session";
    let terminal_key = "\u{1b}[31m\\\"\u{202e}future\n";
    let mut structured = serde_json::json!({
        "content": [{"type": "text", "text": "do not run"}]
    });
    structured["content"][0]
        .as_object_mut()
        .expect("the content block is an object")
        .insert(terminal_key.to_string(), serde_json::json!(true));
    let probes = [
        (
            "sessions".to_string(),
            serde_json::json!({
                "host": "not-this-host",
                "settings": {"thinking": "off", "future": true}
            }),
        ),
        (
            "sessions".to_string(),
            serde_json::json!({
                "host": "not-this-host",
                "settings": {
                    "model": {"api": "openai", "name": "gpt-catalog", "future": true}
                }
            }),
        ),
        (
            "sessions".to_string(),
            serde_json::json!({
                "host": "not-this-host",
                "prompt": {"text": "do not run", "future": true}
            }),
        ),
        (
            "sessions".to_string(),
            serde_json::json!({
                "prompt": {
                    "content": [{"type": "text", "text": "do not run"}],
                    "future": true
                }
            }),
        ),
        (format!("sessions/{missing}/prompt"), structured),
        (
            format!("sessions/{missing}/settings"),
            serde_json::json!({
                "model": {"api": "openai", "name": "gpt-catalog", "future": true}
            }),
        ),
    ];

    for (route, body) in probes {
        let response = http
            .post(format!("{base}/v1/{route}"))
            .json(&body)
            .send()
            .await
            .unwrap_or_else(|error| panic!("{route} did not answer: {error}"));
        assert_eq!(
            response.status(),
            StatusCode::BAD_REQUEST,
            "{route}: {body}"
        );
        let error: ErrorResponse = response.json().await.expect("the protocol error");
        assert_eq!(error.code, "invalid_request", "{route}: {body}");
        assert_eq!(error.message, "malformed request body", "{route}: {body}");
        assert!(
            !error.message.contains(terminal_key),
            "peer text reached the diagnostic: {error:?}",
        );
    }

    assert!(
        fixture
            .host
            .sessions()
            .await
            .expect("the directory")
            .sessions
            .is_empty(),
        "a nested-unknown create minted a session",
    );
    fixture.shutdown().await;
}

/// Misspellings on defaultable commands must not turn into smaller commands.
/// The read-back and inference counter observe the state where that harm lands,
/// not only the 400 returned by the extractor.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: negative observation window"
)]
async fn defaultable_unknown_fields_leave_session_state_untouched() {
    let http = reqwest::Client::new();
    let (fixture, inference) = Fixture::with_gate(
        IdentityGate::local(),
        vec![
            finalized_text_message("prompt should not run"),
            finalized_text_message("compact should not run"),
        ],
    )
    .await;
    let session = fixture.create().await;
    fixture
        .client
        .command(
            &session,
            &RemoteCommand::Tag(TagRequest {
                tag: "keep-me".to_string(),
            }),
        )
        .await
        .expect("seed the tag");
    fixture
        .client
        .command(
            &session,
            &RemoteCommand::Archive(ArchiveRequest { archived: true }),
        )
        .await
        .expect("seed the archive bit");

    let base = fixture.server.url();
    for (route, body) in [
        (
            "prompt",
            serde_json::json!({"text": "do not run", "agennt": {"sub": 2}}),
        ),
        (
            "prompt",
            serde_json::json!({
                "content": [{"type": "text", "text": "do not run"}],
                "agennt": {"sub": 2}
            }),
        ),
        (
            "prompt",
            serde_json::json!({
                "content": [{
                    "type": "image",
                    "data": "aW1hZ2U=",
                    "mime_type": "image/png",
                    "future": true
                }]
            }),
        ),
        (
            "compact",
            serde_json::json!({"instruction": "do not summarize"}),
        ),
        (
            "steer",
            serde_json::json!({"text": "do not run", "future": true}),
        ),
        (
            "settings",
            serde_json::json!({"thinking": "high", "future": true}),
        ),
        ("tag", serde_json::json!({"taq": "clear-by-default"})),
        ("archive", serde_json::json!({"archive": false})),
    ] {
        let response = http
            .post(format!("{base}/v1/sessions/{session}/{route}"))
            .json(&body)
            .send()
            .await
            .expect("the command answers");
        assert_eq!(
            response.status(),
            StatusCode::BAD_REQUEST,
            "{route}: {body}"
        );
    }

    tokio::time::sleep(QUIET).await;
    inference.assert_attempts(0);
    let handles = fixture
        .host
        .local_handles(&session)
        .await
        .expect("the session remains live");
    assert!(
        handles
            .run_config
            .lock()
            .expect("run config mutex poisoned")
            .main
            .thinking
            .is_none(),
        "the settings change landed before its unknown field was refused",
    );
    let row = fixture
        .client
        .sessions()
        .await
        .expect("the session list")
        .sessions
        .into_iter()
        .find(|row| row.id == session)
        .expect("the seeded session");
    assert_eq!(row.tag.as_deref(), Some("keep-me"));
    assert!(row.archived, "a misspelled archive field cleared the bit");

    fixture.shutdown().await;
}

/// A misspelled cancellation target must not fall back to Main. The streamed
/// answer is intentionally slow so the rejected request arrives while Main is
/// working, and the complete durable answer proves no cancellation raced ahead
/// of the decode failure.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: remote catch-up quiet window"
)]
async fn an_unknown_cancel_field_does_not_cancel_main() {
    let expected = "the answer reaches its end";
    let fixture = Fixture::with_provider(scripted(
        vec![finalized_text_message(expected)],
        1,
        Duration::from_millis(20),
    ))
    .await;
    let session = fixture.create().await;
    let mut remote = fixture.remote(&session).await;
    fixture.prompt(&session, "answer slowly").await;
    remote
        .pump_until("Main to start working", |frame| {
            matches!(frame, Frame::State { working: true, .. })
        })
        .await;

    let response = reqwest::Client::new()
        .post(format!(
            "{}/v1/sessions/{session}/cancel",
            fixture.server.url()
        ))
        .json(&serde_json::json!({"agennt": "main"}))
        .send()
        .await
        .expect("the cancel request answers");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let error: ErrorResponse = response.json().await.expect("the protocol error");
    assert_eq!(error.code, "invalid_request");
    assert_eq!(error.message, "malformed request body");

    remote.settle().await;
    assert_eq!(
        assistant_texts(&remote.canonical()),
        vec![expected.to_string()],
        "Main was cancelled after the misspelled target defaulted",
    );
    fixture.shutdown().await;
}

/// The label the host reports for `session` over the wire.
async fn remote_tag(fixture: &Fixture, session: &str) -> Option<String> {
    fixture
        .client
        .sessions()
        .await
        .expect("the sessions read")
        .sessions
        .into_iter()
        .find(|row| row.id == session)
        .expect("the session is listed")
        .tag
}

/// Post a raw tag body, so a test can send shapes the typed request cannot.
async fn post_tag(
    http: &reqwest::Client,
    fixture: &Fixture,
    session: &str,
    body: serde_json::Value,
) -> reqwest::Response {
    http.post(format!(
        "{}/v1/sessions/{session}/tag",
        fixture.server.url()
    ))
    .json(&body)
    .send()
    .await
    .expect("the request reaches the host")
}

/// The tag route sets a label and clears it, and the label reaches the row a
/// client reads back. Clearing travels as the empty string,
/// which is why there is no second route for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_tag_route_sets_and_clears_a_label() {
    let http = reqwest::Client::new();
    let fixture = Fixture::new(Vec::new()).await;
    let session = fixture.create().await;
    assert_eq!(remote_tag(&fixture, &session).await, None);

    let response = post_tag(
        &http,
        &fixture,
        &session,
        serde_json::json!({"tag": " fix-auth "}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert_eq!(
        remote_tag(&fixture, &session).await.as_deref(),
        Some("fix-auth"),
        "the stored label is the trimmed one",
    );

    for clearing in [
        serde_json::json!({"tag": ""}),
        serde_json::json!({"tag": "   "}),
        serde_json::json!({}),
    ] {
        post_tag(
            &http,
            &fixture,
            &session,
            serde_json::json!({"tag": "again"}),
        )
        .await;
        assert_eq!(
            remote_tag(&fixture, &session).await.as_deref(),
            Some("again")
        );
        let response = post_tag(&http, &fixture, &session, clearing.clone()).await;
        assert_eq!(response.status(), StatusCode::ACCEPTED, "{clearing}");
        assert_eq!(
            remote_tag(&fixture, &session).await,
            None,
            "{clearing} clears the label",
        );
    }

    // An unknown session is the ordinary 404, not a tag-specific answer.
    let response = post_tag(
        &http,
        &fixture,
        "2020-01-01-00-00-00-000",
        serde_json::json!({"tag": "nobody"}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let error: ErrorResponse = response.json().await.expect("the error shape");
    assert_eq!(error.code, "unknown_session");
    fixture.shutdown().await;
}

/// Whether the host reports `session` as archived over the wire.
async fn remote_archived(fixture: &Fixture, session: &str) -> bool {
    fixture
        .client
        .sessions()
        .await
        .expect("the sessions read")
        .sessions
        .into_iter()
        .find(|row| row.id == session)
        .expect("the session is listed")
        .archived
}

/// Post a raw archive body, so a test can send shapes the typed request
/// cannot.
async fn post_archive(
    http: &reqwest::Client,
    fixture: &Fixture,
    session: &str,
    body: serde_json::Value,
) -> reqwest::Response {
    http.post(format!(
        "{}/v1/sessions/{session}/archive",
        fixture.server.url()
    ))
    .json(&body)
    .send()
    .await
    .expect("the request reaches the host")
}

/// The archive route sets the bit and clears it, and the bit reaches the row a
/// client reads back. `false` unarchives, which is why there is no second route
/// for it, and a blank body reads as `false` the same way a blank tag body
/// clears a label.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_archive_route_sets_and_clears_the_bit() {
    let http = reqwest::Client::new();
    let fixture = Fixture::new(Vec::new()).await;
    let session = fixture.create().await;
    assert!(!remote_archived(&fixture, &session).await);

    let response = post_archive(
        &http,
        &fixture,
        &session,
        serde_json::json!({"archived": true}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert!(
        remote_archived(&fixture, &session).await,
        "the row a client reads back says the session is put away",
    );

    for clearing in [
        serde_json::json!({"archived": false}),
        serde_json::json!({}),
    ] {
        post_archive(
            &http,
            &fixture,
            &session,
            serde_json::json!({"archived": true}),
        )
        .await;
        assert!(remote_archived(&fixture, &session).await);
        let response = post_archive(&http, &fixture, &session, clearing.clone()).await;
        assert_eq!(response.status(), StatusCode::ACCEPTED, "{clearing}");
        assert!(
            !remote_archived(&fixture, &session).await,
            "{clearing} unarchives the session",
        );
    }

    // An unknown session is the ordinary 404, not an archive-specific answer.
    let response = post_archive(
        &http,
        &fixture,
        "2020-01-01-00-00-00-000",
        serde_json::json!({"archived": true}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let error: ErrorResponse = response.json().await.expect("the error shape");
    assert_eq!(error.code, "unknown_session");
    fixture.shutdown().await;
}

/// A label the store would not keep is a 400 naming why, and it changes
/// nothing: the refusal happens at the wire boundary, so the session is not
/// even materialized for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_label_is_a_400_that_changes_nothing() {
    let http = reqwest::Client::new();
    let fixture = Fixture::new(Vec::new()).await;
    let session = fixture.create().await;
    post_tag(
        &http,
        &fixture,
        &session,
        serde_json::json!({"tag": "keep me"}),
    )
    .await;

    for refused in [
        serde_json::json!({"tag": "two\nlines"}),
        serde_json::json!({"tag": "bell\u{0007}"}),
        serde_json::json!({"tag": "l".repeat(aj_session::MAX_TAG_BYTES + 1)}),
    ] {
        let response = post_tag(&http, &fixture, &session, refused.clone()).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{refused}");
        let error: ErrorResponse = response.json().await.expect("the error shape");
        assert_eq!(error.code, "invalid_request", "{refused}");
        assert!(
            !error.message.is_empty(),
            "the refusal says what was wrong with {refused}",
        );
        assert_eq!(
            remote_tag(&fixture, &session).await.as_deref(),
            Some("keep me"),
            "{refused} left the label alone",
        );
    }
    fixture.shutdown().await;
}

/// A session can be created already labelled, so a client that creates and
/// lists never sees it unlabelled, and a bad label refuses the creation
/// outright rather than leaving an unlabelled session behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_is_created_with_its_label() {
    let fixture = Fixture::new(Vec::new()).await;
    let session = fixture
        .client
        .create_session(CreateSessionRequest {
            tag: Some("fix-auth".to_string()),
            ..CreateSessionRequest::default()
        })
        .await
        .expect("create a labelled session")
        .id;
    assert_eq!(
        remote_tag(&fixture, &session).await.as_deref(),
        Some("fix-auth"),
    );

    let err = fixture
        .client
        .create_session(CreateSessionRequest {
            tag: Some("two\nlines".to_string()),
            ..CreateSessionRequest::default()
        })
        .await
        .expect_err("a label the store would not keep refuses the creation");
    assert_eq!(err.status(), Some(StatusCode::BAD_REQUEST));
    assert_eq!(err.code(), Some("invalid_request"));
    assert_eq!(
        fixture
            .client
            .sessions()
            .await
            .expect("the sessions read")
            .sessions
            .len(),
        1,
        "the refused creation left no session behind",
    );
    fixture.shutdown().await;
}

// ---------------------------------------------------------------------------
// The status vocabulary
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_session_answers_404_on_every_route() {
    let fixture = Fixture::new(Vec::new()).await;
    let missing = "no-such-session";

    let mut refusals = vec![
        fixture.client.tree(missing).await.err(),
        fixture.client.task_output(missing, 1, 0).await.err(),
    ];
    for command in [
        RemoteCommand::Prompt(PromptRequest {
            agent: None,
            input: PromptInput::Text {
                text: "hi".to_string(),
            },
        }),
        RemoteCommand::Steer(SteerRequest {
            text: "hi".to_string(),
            agent: None,
        }),
        RemoteCommand::Cancel(CancelRequest::default()),
        RemoteCommand::Queue(QueueRequest {
            op: QueueOperation::Clear,
            agent: None,
        }),
        RemoteCommand::Compact(CompactRequest::default()),
        RemoteCommand::Settings(SettingsRequest {
            persist: Default::default(),
            agent: None,
            change: SessionSettings {
                thinking: Some("off".to_string()),
                ..SessionSettings::default()
            },
        }),
        RemoteCommand::Head(HeadRequest::entry("whatever".to_string())),
        RemoteCommand::KillTask(1),
    ] {
        refusals.push(fixture.client.command(missing, &command).await.err());
    }
    // The stream route is the one that refuses per session rather than per
    // request, so its refusal is a frame and lives in
    // `a_stream_refuses_one_session_and_serves_the_rest`.

    assert_eq!(refusals.len(), 10, "every session-scoped route is covered");
    for refusal in refusals {
        let err = refusal.expect("an unknown session is refused");
        assert_eq!(err.status(), Some(StatusCode::NOT_FOUND), "got {err}");
        assert_eq!(err.code(), Some("unknown_session"), "got {err}");
    }
    fixture.shutdown().await;
}

/// A stream request never fails wholesale over one bad session:
/// the refusal is a session-scoped frame on an open stream rather than a
/// status, and every other session it named is served on that same stream.
///
/// Over the real transport, because the distinction this pins is exactly the
/// one between an HTTP status and a frame.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stream_refuses_one_session_and_serves_the_rest() {
    let fixture = Fixture::new(Vec::new()).await;
    let session = fixture.create().await;

    let mut events = fixture
        .client
        .events(&[
            // Well-formed and not in the store, and an id the store's grammar
            // refuses outright. Both refuse per session.
            attach("20260101-000000-000"),
            attach("../elsewhere/reachable"),
            attach(&session),
        ])
        .await
        .expect("the stream opens rather than failing as a status");

    let mut refused: Vec<(String, String)> = Vec::new();
    let mut served = false;
    bounded("the healthy session's block", async {
        loop {
            match events.recv().await {
                Some(Ok(Frame::Error { session, code, .. })) => refused.push((session, code)),
                Some(Ok(Frame::CaughtUp { session: ended, .. })) if ended == session => {
                    served = true;
                    return;
                }
                Some(Ok(_)) => continue,
                Some(Err(err)) => panic!("the stream failed: {err}"),
                None => panic!("the stream ended before the healthy session was served"),
            }
        }
    })
    .await;

    assert!(served, "the healthy session's block never arrived");
    assert_eq!(
        refused,
        vec![
            (
                "20260101-000000-000".to_string(),
                "unknown_session".to_string()
            ),
            (
                "../elsewhere/reachable".to_string(),
                "unknown_session".to_string()
            ),
        ],
        "each unresolvable session is refused on the stream, by the id the \
         client named",
    );
    fixture.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_traversal_id_is_refused_at_the_wire_boundary() {
    let fixture = Fixture::new(Vec::new()).await;
    // A readable log just outside the store, so a resolved traversal would
    // find something.
    let outside = fixture._dir.path().join("elsewhere");
    std::fs::create_dir_all(&outside).expect("a directory beside the store");
    std::fs::write(outside.join("reachable.jsonl"), "").expect("a log outside the store");

    // Ids that reach a handler as a path segment. The percent-encoded one is
    // the interesting case: the framework decodes it back into `../` before
    // the handler sees it.
    for id in ["..%2Felsewhere%2Freachable", "sneaky.jsonl", "host-id."] {
        let err = fixture
            .client
            .task_output(id, 1, 0)
            .await
            .err()
            .unwrap_or_else(|| panic!("{id:?} was served"));
        assert_eq!(err.status(), Some(StatusCode::NOT_FOUND), "{id:?}: {err}");
        assert_eq!(err.code(), Some("unknown_session"), "{id:?}: {err}");
    }

    // An id with literal separators never becomes a session route at all: the
    // client's own URL parser resolves the `..` out of the path, so it lands
    // on an endpoint that does not exist. Also 404, and it reaches no store.
    let err = fixture
        .client
        .task_output("../elsewhere/reachable", 1, 0)
        .await
        .err()
        .expect("a traversal path is served by nothing");
    assert_eq!(err.status(), Some(StatusCode::NOT_FOUND), "got {err}");

    // The stream route carries its id in a query parameter, where nothing
    // normalizes it, so this is the one that really exercises the host's
    // gate. It refuses per session, so the refusal is a frame on
    // an open stream rather than a status. An empty id answers the same way.
    for id in ["../elsewhere/reachable", "..", ""] {
        let mut events = fixture
            .client
            .events(&[attach(id)])
            .await
            .unwrap_or_else(|err| panic!("{id:?} did not open a stream: {err}"));
        let (refused, code, _) = refusal(&mut events).await;
        assert_eq!(refused, id, "the refusal names the id the client sent");
        assert_eq!(code, "unknown_session", "{id:?}");
    }

    assert!(
        outside.join("reachable.jsonl").is_file(),
        "the traversal target is still there, untouched",
    );
    fixture.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_malformed_settings_body_answers_400() {
    let fixture = Fixture::new(Vec::new()).await;
    let session = fixture.create().await;

    let bodies = [
        // No axis at all.
        SessionSettings::default(),
        // Two axes: the host applies, logs and publishes one at a time.
        SessionSettings {
            thinking: Some("off".to_string()),
            speed: Some("fast".to_string()),
            ..SessionSettings::default()
        },
        // Names outside the vocabulary, one axis at a time.
        SessionSettings {
            thinking: Some("ludicrous".to_string()),
            ..SessionSettings::default()
        },
        SessionSettings {
            speed: Some("warp!".to_string()),
            ..SessionSettings::default()
        },
        SessionSettings {
            thinking_display: Some("interpretive-dance".to_string()),
            ..SessionSettings::default()
        },
        SessionSettings {
            verbosity: Some("shouty".to_string()),
            ..SessionSettings::default()
        },
        // An incomplete model triple is malformed rather than unservable.
        SessionSettings {
            model: Some(ModelSelection {
                api: String::new(),
                url: None,
                name: "gpt-catalog".to_string(),
            }),
            ..SessionSettings::default()
        },
    ];
    for change in bodies {
        let err = fixture
            .settings(&session, change.clone())
            .await
            .expect_err(&format!("{change:?} is malformed"));
        assert_eq!(err.status(), Some(StatusCode::BAD_REQUEST), "got {err}");
        assert_eq!(err.code(), Some("invalid_request"), "got {err}");
    }

    // A body that is not JSON at all gets the same shape.
    let response = reqwest::Client::new()
        .post(format!(
            "{}/v1/sessions/{session}/settings",
            fixture.server.url()
        ))
        .body("{not json")
        .send()
        .await
        .expect("post");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: ErrorResponse = response.json().await.expect("the protocol's error shape");
    assert_eq!(body.code, "invalid_request");
    fixture.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: remote catch-up quiet window"
)]
async fn a_head_switch_is_refused_with_409_while_a_turn_runs() {
    // A slow-streaming turn, so the switch lands mid-turn.
    let fixture = Fixture::with_provider(scripted(
        vec![finalized_text_message("a fairly long answer to stream")],
        1,
        Duration::from_millis(20),
    ))
    .await;
    let session = fixture.create().await;
    let mut remote = fixture.remote(&session).await;
    fixture.prompt(&session, "hi").await;

    let err = fixture
        .client
        .command(
            &session,
            &RemoteCommand::Head(HeadRequest::entry("whatever".to_string())),
        )
        .await
        .expect_err("a mid-turn head switch is refused");
    assert_eq!(err.status(), Some(StatusCode::CONFLICT));
    assert_eq!(err.code(), Some("conflict"));

    remote.settle().await;
    // Idle again, and now the entry id is what is wrong: a 404, not a 409.
    let err = fixture
        .client
        .command(
            &session,
            &RemoteCommand::Head(HeadRequest::entry("no-such-entry".to_string())),
        )
        .await
        .expect_err("an unknown entry is refused");
    assert_eq!(err.status(), Some(StatusCode::NOT_FOUND));
    assert_eq!(err.code(), Some("unknown_entry"));
    fixture.shutdown().await;
}

/// A head switch names exactly one target. Both fields optional is what lets
/// the two shapes share one body, so the rule is the wire boundary's to
/// enforce, and a blank body decodes to a request naming neither.
#[tokio::test]
async fn a_head_switch_naming_no_target_or_two_answers_400() {
    let http = reqwest::Client::new();
    let fixture = Fixture::new(Vec::new()).await;
    let session = fixture.create().await;

    for body in [
        serde_json::json!({}),
        serde_json::json!({"entry": "entry-1", "before": "entry-2"}),
        // A blank body, which the extractor reads as `{}`.
        serde_json::json!(null),
    ] {
        let mut request = http.post(format!(
            "{}/v1/sessions/{session}/head",
            fixture.server.url()
        ));
        if !body.is_null() {
            request = request.json(&body);
        }
        let response = request.send().await.expect("the request reaches the host");
        assert_eq!(
            response.status(),
            StatusCode::BAD_REQUEST,
            "{body} names no single target",
        );
        let error: ErrorResponse = response.json().await.expect("the error shape");
        assert_eq!(error.code, "invalid_request", "{body}");
    }
    fixture.shutdown().await;
}

/// The `before` shape crosses HTTP and lands on the named entry's parent,
/// which is what makes a branch replace the message it was taken from. An
/// unknown entry is a 404 and the session's first entry is refused,
/// so a client cannot branch a session into having no history.
#[tokio::test]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: remote catch-up quiet window"
)]
async fn a_head_switch_before_an_entry_resolves_over_http() {
    let fixture = Fixture::new(vec![finalized_text_message("answered")]).await;
    let session = fixture.create().await;
    let mut remote = fixture.remote(&session).await;
    fixture.prompt(&session, "hi").await;
    remote.settle().await;

    let (user_message, its_parent, root) = {
        let handles = fixture
            .host
            .local_handles(&session)
            .await
            .expect("the host holds the session live");
        let log = handles.log.lock().await;
        let all = log.all();
        let entries = all.entries_in_order();
        let user = entries
            .iter()
            .find(|entry| {
                matches!(
                    &entry.entry,
                    aj_session::LogEntryKind::Message { message }
                        if matches!(
                            message.as_stored_wire(),
                            Some(aj_models::types::Message::User(_))
                        )
                )
            })
            .expect("the prompt was logged");
        (
            user.id.clone(),
            user.parent_id.clone().expect("a user message has a parent"),
            entries.first().expect("a first entry").id.clone(),
        )
    };

    fixture
        .client
        .command(
            &session,
            &RemoteCommand::Head(HeadRequest::before(user_message.clone())),
        )
        .await
        .expect("branching before a logged message is accepted");
    assert_eq!(
        fixture
            .client
            .tree(&session)
            .await
            .expect("the tree read")
            .head,
        Some(its_parent),
        "the head landed on the message's parent, not on the message",
    );

    let err = fixture
        .client
        .command(
            &session,
            &RemoteCommand::Head(HeadRequest::before("no-such-entry".to_string())),
        )
        .await
        .expect_err("an unknown entry is refused");
    assert_eq!(err.status(), Some(StatusCode::NOT_FOUND));
    assert_eq!(err.code(), Some("unknown_entry"));

    let err = fixture
        .client
        .command(&session, &RemoteCommand::Head(HeadRequest::before(root)))
        .await
        .expect_err("there is nothing before the first entry");
    assert_eq!(err.status(), Some(StatusCode::BAD_REQUEST));
    assert_eq!(err.code(), Some("invalid_request"));
    fixture.shutdown().await;
}

/// A session another host holds is a 409 `locked`: materializing takes the
/// session's advisory lock, and a second writer on one log would corrupt it.
/// Every route that would materialize answers it. A read does not
/// materialize: the tree is answered from the store whoever holds the lock,
/// and the task-output read answers for a cold session.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: remote catch-up quiet window"
)]
async fn a_session_another_host_holds_answers_409_locked() {
    let fixture = Fixture::new(vec![
        finalized_text_message("answered"),
        finalized_text_message("still mine"),
    ])
    .await;
    let session = fixture.create().await;
    let mut remote = fixture.remote(&session).await;
    // A turn first, so the log exists on disk and the store scan finds it: the
    // log is created lazily and a session with nothing in it is not discoverable.
    fixture.prompt(&session, "hi").await;
    remote.settle().await;
    let (rival_host, rival_server, rival) = fixture.rival().await;

    // The session is on disk, so the rival's directory lists it. What it
    // cannot do is take it over.
    assert!(
        rival
            .sessions()
            .await
            .expect("the sessions read")
            .sessions
            .iter()
            .any(|entry| entry.id == session),
        "the rival shares the store, so it discovers the session",
    );

    // The stream refuses per session, so the lock's refusal is a
    // frame on an open stream rather than a status.
    let mut events = rival
        .events(&[attach(&session)])
        .await
        .expect("the stream opens");
    let (refused, code, message) = refusal(&mut events).await;
    assert_eq!(
        (refused.as_str(), code.as_str()),
        (session.as_str(), "locked")
    );
    assert!(message.contains("is held by"), "got {message}");
    drop(events);

    let prompt = RemoteCommand::Prompt(PromptRequest {
        agent: None,
        input: PromptInput::Text {
            text: "mine now".to_string(),
        },
    });
    let err = rival.command(&session, &prompt).await;
    let err = err.expect_err("the lock refuses");
    assert_eq!(err.status(), Some(StatusCode::CONFLICT), "got {err}");
    assert_eq!(err.code(), Some("locked"), "got {err}");

    // The tree is read from the store, which the holder's lock does not
    // close, so the rival answers what the holder answers.
    let tree = rival.tree(&session).await.expect("the tree read");
    let held = fixture
        .client()
        .tree(&session)
        .await
        .expect("the tree read");
    assert_eq!(
        serde_json::to_value(&tree).unwrap(),
        serde_json::to_value(&held).unwrap(),
    );
    assert!(!tree.segments.is_empty());

    // The task-output read does not materialize either, so it answers for a
    // session that is cold as far as this host is concerned. A lock refusal
    // here would be wrong: nothing about it takes the log.
    let unknown = rival
        .task_output(&session, 1, 0)
        .await
        .expect_err("a session this host does not hold has no task to read");
    assert_eq!(
        unknown.status(),
        Some(StatusCode::NOT_FOUND),
        "got {unknown}"
    );
    assert_eq!(unknown.code(), Some("unknown_task"), "got {unknown}");

    // And the first host still has it: the refused materialization touched
    // neither the log nor the lock.
    fixture.prompt(&session, "again").await;
    remote.settle().await;
    assert_eq!(
        assistant_texts(&remote.canonical()),
        vec!["answered".to_string(), "still mine".to_string()],
        "the holder still drives the session",
    );

    rival_host.shutdown().await;
    rival_server.shutdown().await;
    fixture.shutdown().await;
}

/// A model the host cannot serve is a 409, not a 400: nothing about the
/// request is malformed and another host may well serve it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_model_the_host_does_not_have_answers_409() {
    let fixture = Fixture::new(Vec::new()).await;
    let session = fixture.create().await;

    let err = fixture
        .settings(
            &session,
            SessionSettings {
                model: Some(ModelSelection {
                    api: "anthropic".to_string(),
                    url: None,
                    name: "claude-not-in-this-catalog".to_string(),
                }),
                ..SessionSettings::default()
            },
        )
        .await
        .expect_err("the host has no such model");
    assert_eq!(err.status(), Some(StatusCode::CONFLICT));
    assert_eq!(err.code(), Some("unsupported"));
    fixture.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_endpoint_answers_404() {
    let fixture = Fixture::new(Vec::new()).await;

    let response = reqwest::Client::new()
        .get(format!("{}/v1/nothing-here", fixture.server.url()))
        .send()
        .await
        .expect("a request to a route that does not exist");

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body: ErrorResponse = response.json().await.expect("the protocol's error shape");
    assert_eq!(body.code, "unknown_endpoint");
    fixture.shutdown().await;
}

/// Omitting persistence keeps a network settings change session-only.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_remote_settings_change_without_persistence_is_session_only() {
    let fixture = Fixture::new(vec![finalized_text_message("answered")]).await;
    let session = fixture.create().await;
    let mut remote = fixture.remote(&session).await;
    let before = fixture.config_snapshot();

    fixture
        .settings(
            &session,
            SessionSettings {
                thinking: Some("high".to_string()),
                ..SessionSettings::default()
            },
        )
        .await
        .expect("the change applies");
    remote
        .pump_until(
            "the refreshed state frame",
            |frame| matches!(frame, Frame::State { settings, .. } if settings.thinking == "high"),
        )
        .await;

    // A persisting change mutates the user layer and the effective config in
    // memory before it writes a file, so an untouched pair is evidence that
    // nothing was written.
    assert_eq!(
        fixture.config_snapshot(),
        before,
        "a remote change touched the host's configuration",
    );
    fixture.shutdown().await;
}

/// A settings change that stores no entry is confirmed in the command's
/// answer, and the answer crosses the HTTP seam: on a draft its body carries
/// the confirmation for the client that asked. Once the session is stored
/// the answer is empty, because the change's entry shows it to every client.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_draft_s_settings_change_is_confirmed_in_the_answer_over_the_wire() {
    let fixture = Fixture::new(vec![finalized_text_message("answered")]).await;
    let session = fixture.create().await;
    let change = |level: &str| {
        RemoteCommand::Settings(SettingsRequest {
            persist: Default::default(),
            agent: None,
            change: SessionSettings {
                thinking: Some(level.to_string()),
                ..SessionSettings::default()
            },
        })
    };
    let drafted = fixture.client.command(&session, &change("high")).await;
    let drafted = drafted.expect("the change applies to the draft");
    assert!(
        matches!(&drafted, CommandOutcome::Confirmed(text) if text.contains("high")),
        "{drafted:?}",
    );

    // The prompt is accepted when it is stored, and the session with it.
    fixture.prompt(&session, "store it").await;
    let stored = fixture.client.command(&session, &change("low")).await;
    let stored = stored.expect("the change applies to the stored session");
    assert!(matches!(stored, CommandOutcome::Accepted), "{stored:?}");
    fixture.shutdown().await;
}

// ---------------------------------------------------------------------------
// The stream
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: remote catch-up quiet window"
)]
async fn a_prompt_drives_a_turn_observed_on_the_stream() {
    let fixture = Fixture::new(tool_turn()).await;
    let session = fixture.create().await;
    let mut remote = fixture.remote(&session).await;

    fixture.prompt(&session, "check the goal").await;
    remote.settle().await;

    let state = remote.canonical();
    CutScenario::ToolTurn.assert_completed(&state);
    assert!(
        !remote.client.working(),
        "the host reported the turn finished",
    );
    assert!(
        remote.client.cursor().is_some(),
        "durable frames advanced the cursor",
    );
    fixture.shutdown().await;
}

/// One stream carries every session it names, each with its own block.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_stream_attaches_several_sessions() {
    let fixture = Fixture::new(Vec::new()).await;
    let first = fixture.create().await;
    let second = fixture.create().await;

    let mut events = fixture
        .client
        .events(&[
            AttachRequest {
                session: first.clone(),
                cursor: None,
            },
            AttachRequest {
                session: second.clone(),
                cursor: None,
            },
        ])
        .await
        .expect("attach two sessions");

    let mut blocks = Vec::new();
    bounded("both attach blocks", async {
        while blocks.len() < 2 {
            match events.recv().await {
                Some(Ok(Frame::CaughtUp { session, .. })) => blocks.push(session),
                Some(Ok(_)) => {}
                Some(Err(err)) => panic!("the stream failed: {err}"),
                None => panic!("the stream closed early"),
            }
        }
    })
    .await;
    blocks.sort();
    let mut expected = vec![first, second];
    expected.sort();
    assert_eq!(blocks, expected, "one block per named session");
    fixture.shutdown().await;
}

/// An idle stream heartbeats with a real frame, and the timer restarts after
/// every write, so a client can tell a live connection from a stalled one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(not(feature = "slow-tests"), ignore = "slow: real heartbeat interval")]
async fn an_idle_stream_heartbeats_with_a_real_frame() {
    let fixture = Fixture::build(
        scripted(Vec::new(), 0, Duration::ZERO),
        IdentityGate::local(),
        Duration::from_millis(80),
    )
    .await;
    let session = fixture.create().await;
    let mut events = fixture
        .client
        .events(&[AttachRequest {
            session: session.clone(),
            cursor: None,
        }])
        .await
        .expect("attach");

    let mut heartbeats = 0;
    bounded("two heartbeats", async {
        while heartbeats < 2 {
            match events.recv().await {
                Some(Ok(Frame::Heartbeat)) => heartbeats += 1,
                Some(Ok(_)) => {}
                Some(Err(err)) => panic!("the stream failed: {err}"),
                None => panic!("the stream closed early"),
            }
        }
    })
    .await;
    assert_eq!(heartbeats, 2, "the idle timer restarts after each write");
    fixture.shutdown().await;
}

/// A burst of streaming snapshots reaches a client that keeps up as a few
/// coalesced frames, ending on the final one, with the reliable frame behind
/// the burst still after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: paced streaming and coalescing"
)]
async fn a_streaming_burst_reaches_the_client_coalesced() {
    // One delta per character, about a millisecond apart: far more snapshots
    // than pacing windows, and slow enough that an unpaced writer keeps up.
    const DELTAS: usize = 300;
    let reply = "x".repeat(DELTAS);
    let fixture = Fixture::with_provider(scripted(
        vec![finalized_text_message(&reply)],
        1,
        Duration::from_millis(1),
    ))
    .await;
    let session = fixture.create().await;
    let mut events = fixture
        .client
        .events(&[attach(&session)])
        .await
        .expect("attach");
    bounded("the attach block", async {
        while !matches!(events.recv().await, Some(Ok(Frame::CaughtUp { .. }))) {}
    })
    .await;
    fixture.prompt(&session, "stream something").await;

    // Every snapshot up to the assistant's `MessageEnd`, then any after it
    // up to the turn's `AgentEnd`, of which there must be none.
    let mut updates = Vec::new();
    let mut final_message = None;
    let mut late = 0;
    bounded("the end of the turn", async {
        loop {
            let frame = match events.recv().await {
                Some(Ok(frame)) => frame,
                other => panic!("the stream failed: {other:?}"),
            };
            // The response the frame commits, or what it announces.
            for (_, message) in aj_app::test_support::stored_messages(std::slice::from_ref(&frame))
            {
                if let Some(Message::Assistant(message)) = message.as_stored_wire() {
                    final_message = Some(message.clone());
                }
            }
            let Frame::Event { event, .. } = &frame else {
                continue;
            };
            match event.known() {
                Some(AgentEvent::MessageUpdate { event, .. }) if final_message.is_none() => {
                    updates.push(event.partial().clone());
                }
                Some(AgentEvent::MessageUpdate { .. }) => late += 1,
                Some(AgentEvent::AgentEnd {
                    agent_id: AgentId::Main,
                    ..
                }) => return,
                _ => {}
            }
        }
    })
    .await;

    let final_message = final_message.expect("the assistant's message was committed");
    assert!(
        updates.len() * 4 < DELTAS,
        "{} snapshots of {DELTAS} deltas reached the client, so they were not coalesced",
        updates.len(),
    );
    let last = updates.last().expect("at least one snapshot arrived");
    assert_eq!(
        serde_json::to_value(last).unwrap(),
        serde_json::to_value(&final_message).unwrap(),
        "the last snapshot delivered is the final one",
    );
    assert_eq!(
        late, 0,
        "a snapshot arrived after the entry published behind it"
    );
    fixture.shutdown().await;
}

/// A stream whose attach block stops arriving sends no heartbeat, so the stall
/// reads as a dead stream and the client's ordinary recovery re-attaches.
///
/// The stall is a block waiting on its session's log lock, held here, after
/// another session's block on the same stream completed. A heartbeat in that
/// window would tell the client the stream is healthy while the block it
/// waits for never comes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: heartbeat and silence intervals"
)]
async fn a_stalled_block_withholds_the_heartbeat() {
    let fixture = Fixture::build(
        scripted(Vec::new(), 0, Duration::ZERO),
        IdentityGate::local(),
        Duration::from_millis(80),
    )
    .await;
    let served = fixture.create().await;
    let stalled = fixture.create().await;
    let log = fixture
        .host
        .local_handles(&stalled)
        .await
        .expect("live session")
        .log;
    let held = log.lock().await;
    let client = fixture.client().with_silence(Duration::from_millis(600));
    let both = [attach(&served), attach(&stalled)];
    let mut events = client.events(&both).await.expect("attach");

    let mut caught = Vec::new();
    let mut heartbeats = 0;
    let err = bounded("the stalled stream to fall silent", async {
        loop {
            match events.recv().await {
                Some(Ok(Frame::CaughtUp { session, .. })) => caught.push(session),
                Some(Ok(Frame::Heartbeat)) => heartbeats += 1,
                Some(Ok(_)) => {}
                Some(Err(err)) => return err,
                None => panic!("the stream ended instead of going silent"),
            }
        }
    })
    .await;
    assert_eq!(
        caught,
        vec![served.clone()],
        "the first block is served whole"
    );
    assert_eq!(heartbeats, 0, "the host heartbeat over an incomplete block");
    assert!(matches!(err, RemoteError::Silent(_)), "got {err:?}");

    // The stall clears, and the re-attach a lost stream earns serves both.
    drop(held);
    let mut events = client.events(&both).await.expect("re-attach");
    let mut caught = Vec::new();
    bounded("both blocks on the re-attach", async {
        while caught.len() < 2 {
            match events.recv().await {
                Some(Ok(Frame::CaughtUp { session, .. })) => caught.push(session),
                Some(Ok(_)) => {}
                other => panic!("the re-attach failed: {other:?}"),
            }
        }
    })
    .await;
    caught.sort();
    let mut expected = vec![served, stalled];
    expected.sort();
    assert_eq!(caught, expected);
    fixture.shutdown().await;
}

/// Silence is what a dead stream looks like to a client, and it has to end
/// with an error the caller can reconnect from.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: real stream silence timeout"
)]
async fn a_silent_stream_is_reported_dead() {
    // A heartbeat interval far beyond the client's tolerance, so the stream
    // is alive and silent, which is exactly the case under test.
    let fixture = Fixture::build(
        scripted(Vec::new(), 0, Duration::ZERO),
        IdentityGate::local(),
        Duration::from_secs(60),
    )
    .await;
    let session = fixture.create().await;
    let client = fixture.client().with_silence(Duration::from_millis(200));
    let mut events = client
        .events(&[AttachRequest {
            session: session.clone(),
            cursor: None,
        }])
        .await
        .expect("attach");

    // The host still has a `list` frame to publish on its coalescing tick,
    // so the silence is only reached once everything it owed has been read.
    let err = bounded("the silence to be noticed", async {
        loop {
            match events.recv().await {
                Some(Ok(_)) => continue,
                Some(Err(err)) => return err,
                None => panic!("the stream ended instead of going silent"),
            }
        }
    })
    .await;

    assert!(matches!(err, RemoteError::Silent(_)), "got {err:?}");
    assert!(
        bounded("the stream to end", events.recv()).await.is_none(),
        "a dead stream stays dead",
    );
    fixture.shutdown().await;
}

/// The silence deadline belongs to the stream, not to a call on it.
///
/// The drive loop never parks on the stream alone: it drains with `try_recv`
/// every iteration and re-creates its awaiting `recv` future whenever another
/// `select!` arm wins. A deadline measured from the call would restart on
/// every one of those, and a host wedged mid-turn (whose spinner keeps the
/// loop iterating) would never be declared dead.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: real stream silence timeout"
)]
async fn a_silent_stream_is_reported_dead_to_a_polling_client() {
    let silence = Duration::from_millis(300);
    // A heartbeat interval far beyond the client's tolerance, so the stream is
    // alive and silent, which is exactly the case under test.
    let fixture = Fixture::build(
        scripted(Vec::new(), 0, Duration::ZERO),
        IdentityGate::local(),
        Duration::from_secs(60),
    )
    .await;
    let session = fixture.create().await;
    let control = Control::remote(fixture.client().with_silence(silence));
    let mut stream = control
        .attach_all(&[AttachRequest {
            session: session.clone(),
            cursor: None,
        }])
        .await
        .expect("the attach is served");

    // The loop's shape: drain what is ready, then go do something else. Held
    // for well past the tolerance, so a deadline the drain restarts leaves the
    // stream looking alive forever.
    let polling_until = std::time::Instant::now() + silence * 3;
    while std::time::Instant::now() < polling_until {
        while stream.try_recv().is_some() {}
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // `try_recv` holds the failure back for `recv`, which is the one place the
    // loop reacts to a lost stream. It has to be there already: a `recv` that
    // has to wait out a silence window of its own is a deadline the drain
    // above kept resetting.
    let waited = std::time::Instant::now();
    let frame = bounded("the silence to be reported", stream.recv()).await;
    let waited = waited.elapsed();
    let ControlFrame::Lost(err) = frame else {
        panic!("a stream silent for {silence:?} is still reported live");
    };
    assert!(
        err.to_string().contains("silent"),
        "the loss names the silence: {err}",
    );
    assert!(
        waited < silence,
        "the loss was noticed only by this call, after {waited:?} of its own",
    );
    fixture.shutdown().await;
}

/// Opening the stream is bounded even though the body it opens is not: a host
/// that accepts the connection and never answers must not park the caller,
/// which for the TUI's reconnect path would freeze input and redraw with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg_attr(not(feature = "slow-tests"), ignore = "slow: real stream-open timeout")]
async fn opening_a_stream_against_a_mute_host_is_abandoned() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a loopback port");
    let addr = listener.local_addr().expect("the bound address");
    // Accepts and holds: the connection is established, the response head
    // never comes.
    let mute = tokio::spawn(async move {
        let mut accepted = Vec::new();
        while let Ok((socket, _)) = listener.accept().await {
            accepted.push(socket);
        }
    });

    let client = RemoteClient::new(&format!("http://{addr}"))
        .expect("client")
        .with_open_timeout(Duration::from_millis(200));
    let Err(err) = bounded(
        "the open to be abandoned",
        client.events(&[AttachRequest {
            session: "whatever".to_string(),
            cursor: None,
        }]),
    )
    .await
    else {
        panic!("a mute host answered a stream request");
    };

    assert!(
        matches!(&err, RemoteError::Stream(reason) if reason.contains("did not answer")),
        "got {err:?}",
    );
    mute.abort();
}

// ---------------------------------------------------------------------------
// Client decode rules the real host cannot produce
// ---------------------------------------------------------------------------

/// A one-read history peer. The channel gates every body chunk, including EOF.
/// `closed()` observes the HTTP body being dropped, not a server task stopping.
pub(crate) struct HistoryPeer {
    pub url: String,
    pub chunks: tokio::sync::mpsc::Sender<String>,
    pub requests: tokio::sync::mpsc::Receiver<String>,
    serving: tokio::task::JoinHandle<()>,
}

impl Drop for HistoryPeer {
    fn drop(&mut self) {
        self.serving.abort();
    }
}

pub(crate) async fn history_peer(id: &str, name: &str) -> HistoryPeer {
    use axum::routing::get;
    use futures::StreamExt;

    let hello = serde_json::json!({
        "protocol": PROTOCOL_VERSION, "app_version": "0", "host_id": id,
        "name": name,
    });
    let (chunks, receiver) = tokio::sync::mpsc::channel::<String>(8);
    let receiver = Arc::new(StdMutex::new(Some(receiver)));
    let (requested, requests) = tokio::sync::mpsc::channel(8);
    let history = get(move |uri: axum::http::Uri| {
        let receiver = receiver.lock().unwrap().take().expect("one history read");
        let requested = requested.clone();
        async move {
            requested.send(uri.path().to_string()).await.unwrap();
            let body = futures::stream::unfold(receiver, |mut receiver| async move {
                receiver
                    .recv()
                    .await
                    .map(|chunk| (Ok::<_, std::convert::Infallible>(chunk), receiver))
            });
            axum::response::Response::builder()
                .header("content-type", "text/event-stream")
                .body(axum::body::Body::from_stream(body))
                .unwrap()
        }
    });
    let app = axum::Router::new()
        .route(
            "/v1/hello",
            get(move || {
                let hello = hello.clone();
                async move { axum::Json(hello) }
            }),
        )
        .route(
            "/v1/events",
            get(|| async {
                axum::response::sse::Sse::new(
                    futures::stream::iter([Ok::<_, std::convert::Infallible>(
                        axum::response::sse::Event::default().data(
                            serde_json::json!({"kind": "list", "sessions": [{
                                "id": "workspace", "live": true, "working": false,
                                "queued": {"steering": 0, "follow_up": 0}, "tasks": 0,
                                "last_activity": "2026-01-01T00:00:00Z"
                            }]})
                            .to_string(),
                        ),
                    )])
                    .chain(futures::stream::pending()),
                )
            }),
        )
        .route("/v1/prompt-history/stream", history.clone())
        .route("/v1/sessions/{id}/prompt-history/stream", history);
    let listener = tokio::net::TcpListener::bind(addr("127.0.0.1:0"))
        .await
        .unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let serving = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    HistoryPeer {
        url,
        chunks,
        requests,
        serving,
    }
}

pub(crate) fn history_value(texts: &[&str]) -> aj_wire::PromptHistory {
    aj_wire::PromptHistory {
        prompts: texts
            .iter()
            .map(|text| aj_wire::HistoryPrompt {
                text: (*text).into(),
                project: None,
                timestamp: "2026-01-01T00:00:00Z".parse().unwrap(),
            })
            .collect(),
        incomplete: Vec::new(),
    }
}

pub(crate) fn history_event(event: &str, value: &impl serde::Serialize) -> String {
    format!(
        "event: {event}\ndata: {}\n\n",
        serde_json::to_string(value).unwrap()
    )
}

pub(crate) async fn history_update(
    updates: &mut tokio::sync::watch::Receiver<aj_wire::PromptHistory>,
    predicate: impl Fn(&aj_wire::PromptHistory) -> bool,
) -> aj_wire::PromptHistory {
    bounded("a history snapshot", async {
        loop {
            let value = updates.borrow_and_update().clone();
            if predicate(&value) {
                return value;
            }
            updates
                .changed()
                .await
                .expect("history ended before the expected snapshot");
        }
    })
    .await
}

#[tokio::test]
async fn prompt_history_delivers_before_completion_and_stops_at_complete() {
    for session in [None, Some("workspace")] {
        let mut peer = history_peer("host", "host").await;
        let client = RemoteClient::new(&peer.url).unwrap();
        let (updates, mut observed) = tokio::sync::watch::channel(Default::default());
        let read =
            tokio::spawn(async move { client.stream_prompt_history(session, updates).await });
        let path = bounded("history request", peer.requests.recv())
            .await
            .unwrap();
        assert_eq!(
            path,
            match session {
                None => "/v1/prompt-history/stream",
                Some(_) => "/v1/sessions/workspace/prompt-history/stream",
            }
        );
        let partial = history_value(&["early"]);
        // Split a frame across body chunks so HTTP chunk boundaries cannot act as delimiters.
        let event = history_event("snapshot", &partial);
        let (first, rest) = event.split_at(event.len() / 2);
        peer.chunks.send(first.to_string()).await.unwrap();
        peer.chunks.send(rest.to_string()).await.unwrap();
        history_update(&mut observed, |value| value == &partial).await;
        assert!(!read.is_finished(), "a snapshot is not completion");
        let complete = history_value(&["late", "early"]);
        peer.chunks
            .send(history_event("complete", &complete))
            .await
            .unwrap();
        assert_eq!(
            bounded("terminal history", read).await.unwrap().unwrap(),
            complete
        );
        assert_eq!(*observed.borrow(), complete);
        // The producer is still open. Completion must not wait for transport EOF.
        bounded("completed read releases its body", peer.chunks.closed()).await;
    }
}

#[tokio::test]
async fn prompt_history_failure_preserves_provisional_snapshot() {
    for terminal in ["eof", "truncated", "error"] {
        let mut peer = history_peer("host", "host").await;
        let client = RemoteClient::new(&peer.url).unwrap();
        let (updates, mut observed) = tokio::sync::watch::channel(Default::default());
        let read = tokio::spawn(async move { client.stream_prompt_history(None, updates).await });
        bounded("history request", peer.requests.recv())
            .await
            .unwrap();
        let partial = history_value(&["keep me"]);
        peer.chunks
            .send(history_event("snapshot", &partial))
            .await
            .unwrap();
        history_update(&mut observed, |value| value == &partial).await;
        if terminal == "error" {
            peer.chunks
                .send(history_event(
                    "error",
                    &serde_json::json!({
                        "code": "history_failed", "message": "scripted read failure"
                    }),
                ))
                .await
                .unwrap();
        } else {
            // An incomplete final SSE frame cannot stand in for `complete`.
            if terminal == "truncated" {
                peer.chunks
                    .send("event: complete\ndata: {".into())
                    .await
                    .unwrap();
            }
            let (replacement, _) = tokio::sync::mpsc::channel(1);
            drop(std::mem::replace(&mut peer.chunks, replacement));
        }
        let error = bounded("failed history", read)
            .await
            .unwrap()
            .expect_err("no completion");
        if terminal == "error" {
            assert!(error.to_string().contains("scripted read failure"));
        }
        assert_eq!(*observed.borrow(), partial);
    }
}

#[tokio::test]
async fn prompt_history_cancellation_closes_the_http_body() {
    let mut peer = history_peer("host", "host").await;
    let client = RemoteClient::new(&peer.url).unwrap();
    let (updates, mut observed) = tokio::sync::watch::channel(Default::default());
    let read = tokio::spawn(async move { client.stream_prompt_history(None, updates).await });
    bounded("history request", peer.requests.recv())
        .await
        .unwrap();
    let partial = history_value(&["early"]);
    peer.chunks
        .send(history_event("snapshot", &partial))
        .await
        .unwrap();
    history_update(&mut observed, |value| value == &partial).await;
    read.abort();
    assert!(
        bounded("cancelled read", read)
            .await
            .unwrap_err()
            .is_cancelled()
    );
    bounded("cancelled read releases its body", peer.chunks.closed()).await;
}

#[tokio::test]
async fn prompt_history_completes_empty_reads_and_reports_host_errors() {
    let fixture = Fixture::new(vec![]).await;
    let session = fixture.create().await;
    for scope in [None, Some(session.as_str())] {
        let (updates, _) = tokio::sync::watch::channel(Default::default());
        let result = bounded(
            "empty history completion",
            fixture.client.stream_prompt_history(scope, updates),
        )
        .await
        .unwrap();
        assert_eq!(result, aj_wire::PromptHistory::default());
    }
    let (updates, _) = tokio::sync::watch::channel(Default::default());
    let error = bounded(
        "unknown session",
        fixture
            .client
            .stream_prompt_history(Some("missing"), updates),
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("unknown_session"));
    fixture.shutdown().await;
}

/// A stand-in server that answers canned bodies: a frame kind this build
/// does not know, a malformed known frame, a protocol from the future.
pub(crate) async fn canned_server(
    hello: serde_json::Value,
    frames: Vec<String>,
) -> (String, tokio::task::JoinHandle<()>) {
    use axum::response::sse::{Event, Sse};
    use axum::routing::get;

    let app = axum::Router::new()
        .route(
            "/v1/hello",
            get(move || {
                let hello = hello.clone();
                async move { axum::Json(hello) }
            }),
        )
        .route(
            "/v1/events",
            get(move || {
                let frames = frames.clone();
                async move {
                    Sse::new(futures::stream::iter(frames.into_iter().map(|data| {
                        Ok::<_, std::convert::Infallible>(Event::default().data(data))
                    })))
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind(addr("127.0.0.1:0"))
        .await
        .expect("bind");
    let bound = listener.local_addr().expect("local addr");
    let serving = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{bound}"), serving)
}

/// A peer whose hello names `protocol`, counting every request after the
/// handshake. Callers use the count to prove an incompatible peer receives no
/// create, command, read, or event-attachment request.
pub(crate) async fn counted_protocol_peer(
    protocol: u32,
    host_id: &str,
) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    use axum::routing::{any, get};

    let hello = serde_json::json!({
        "protocol": protocol,
        "app_version": "0",
        "host_id": host_id,
    });
    let requests = Arc::new(AtomicUsize::new(0));
    let app = axum::Router::new()
        .route(
            "/v1/hello",
            get(move || {
                let hello = hello.clone();
                async move { axum::Json(hello) }
            }),
        )
        .fallback(any({
            let requests = Arc::clone(&requests);
            move || {
                let requests = Arc::clone(&requests);
                async move {
                    requests.fetch_add(1, Ordering::SeqCst);
                    StatusCode::NO_CONTENT
                }
            }
        }));
    let listener = tokio::net::TcpListener::bind(addr("127.0.0.1:0"))
        .await
        .expect("bind");
    let bound = listener.local_addr().expect("local addr");
    let serving = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{bound}"), requests, serving)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_protocol_this_build_does_not_speak_fails_the_handshake() {
    let (url, serving) = canned_server(
        serde_json::json!({
            "protocol": PROTOCOL_VERSION + 1,
            "app_version": "9.9.9",
            "host_id": "future",
        }),
        Vec::new(),
    )
    .await;

    let err = RemoteClient::new(&url)
        .expect("client")
        .hello()
        .await
        .expect_err("a newer protocol is not spoken");

    assert!(
        matches!(err, RemoteError::Protocol { found, expected }
            if found == PROTOCOL_VERSION + 1 && expected == PROTOCOL_VERSION),
        "got {err:?}",
    );
    serving.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_frame_kind_is_skipped_and_a_malformed_known_one_errors() {
    let (url, serving) = canned_server(
        serde_json::json!({"protocol": PROTOCOL_VERSION, "app_version": "0", "host_id": "canned"}),
        vec![
            // A kind from a newer peer: discarded by an endpoint client.
            r#"{"kind":"something_newer","session":"s","payload":{"a":1}}"#.to_string(),
            r#"{"kind":"heartbeat"}"#.to_string(),
            // A known kind missing required fields: an error, not a downgrade.
            r#"{"kind":"caught_up","session":"s"}"#.to_string(),
        ],
    )
    .await;
    let client = RemoteClient::new(&url).expect("client");
    let mut events = client.events(&[]).await.expect("open the canned stream");

    assert!(
        matches!(
            bounded("the heartbeat", events.recv()).await,
            Some(Ok(Frame::Heartbeat))
        ),
        "the unknown kind was skipped and the next frame delivered",
    );
    let err = bounded("the malformed frame", events.recv())
        .await
        .expect("an item")
        .expect_err("a malformed known frame is an error");
    assert!(matches!(err, RemoteError::Decode(_)), "got {err:?}");
    assert!(
        bounded("the end of the stream", events.recv())
            .await
            .is_none(),
        "a failed stream ends",
    );
    serving.abort();
}

/// The same stream read as decoded frames keeps the unknown kind, with its
/// JSON intact. That is the form a gateway forwards from, so the
/// discarding an endpoint client does must not be the only way to read a
/// stream.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_decoded_stream_keeps_an_unknown_frame_whole() {
    let (url, serving) = canned_server(
        serde_json::json!({"protocol": PROTOCOL_VERSION, "app_version": "0", "host_id": "canned"}),
        vec![
            r#"{"kind":"something_newer","session":"s","payload":{"a":1}}"#.to_string(),
            r#"{"kind":"heartbeat"}"#.to_string(),
            r#"{"kind":"caught_up","session":"s"}"#.to_string(),
        ],
    )
    .await;
    let client = RemoteClient::new(&url).expect("client");
    let mut events = client.events(&[]).await.expect("open the canned stream");

    let frame = bounded("the unknown frame", events.recv_decoded())
        .await
        .expect("an item")
        .expect("an unknown kind is not an error");
    let DecodedFrame::Unknown { kind, raw } = frame else {
        panic!("the unknown kind decoded as known");
    };
    assert_eq!(kind, "something_newer");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(raw.get()).expect("the retained JSON"),
        serde_json::json!({"kind":"something_newer","session":"s","payload":{"a":1}}),
        "the whole frame is retained, not just the fields this build knows",
    );

    let frame = bounded("the heartbeat", events.recv_decoded())
        .await
        .expect("an item")
        .expect("a known kind");
    assert!(
        matches!(frame, DecodedFrame::Known(known) if matches!(known.value(), Frame::Heartbeat)),
        "a known kind still decodes",
    );
    // A malformed known frame is an error on this form too: it is the same
    // reliable frame nobody can apply.
    let err = bounded("the malformed frame", events.recv_decoded())
        .await
        .expect("an item")
        .expect_err("a malformed known frame is an error");
    assert!(matches!(err, RemoteError::Decode(_)), "got {err:?}");
    assert!(
        bounded("the end of the stream", events.recv_decoded())
            .await
            .is_none(),
        "a failed stream ends",
    );
    serving.abort();
}

#[test]
fn a_base_url_has_to_be_absolute_http() {
    for base in ["", "not a url", "ftp://host", "host:6161", "/v1"] {
        assert!(
            matches!(RemoteClient::new(base), Err(RemoteError::InvalidUrl { .. })),
            "{base:?} is not a base url",
        );
    }
    let client = RemoteClient::new("http://127.0.0.1:6161/").expect("a base url");
    assert_eq!(
        client.base(),
        "http://127.0.0.1:6161",
        "the trailing slash goes, so routes concatenate cleanly",
    );
}

// ---------------------------------------------------------------------------
// The identity gate over HTTP
// ---------------------------------------------------------------------------

const PROBED_ROUTES: [&str; 18] = [
    "GET /v1/hello",
    "GET /v1/sessions",
    "POST /v1/sessions",
    "GET /v1/sessions/{id}/tasks/1/output",
    "GET /v1/sessions/{id}/tree",
    "GET /v1/sessions/{id}/env",
    "GET /v1/events",
    "POST /v1/sessions/{id}/cancel",
    "POST /v1/sessions/{id}/queue",
    "POST /v1/sessions/{id}/settings",
    "POST /v1/sessions/{id}/env",
    "POST /v1/sessions/{id}/tag",
    "POST /v1/sessions/{id}/archive",
    "POST /v1/sessions/{id}/head",
    "POST /v1/sessions/{id}/tasks/1/kill",
    "POST /v1/sessions/{id}/compact",
    "POST /v1/sessions/{id}/prompt",
    "POST /v1/sessions/{id}/steer",
];

struct RouteProbe {
    route: String,
    status: StatusCode,
    error: Option<ErrorResponse>,
}

/// Name a probe from the HTTP request that will be executed, rather than from
/// a parallel label that could silently drift to another route.
fn probed_route(request: &reqwest::Request, session: &str) -> String {
    let session_path = format!("/v1/sessions/{session}");
    let path = request
        .url()
        .path()
        .replacen(&session_path, "/v1/sessions/{id}", 1);
    format!("{} {path}", request.method())
}

async fn probe_requests(
    http: &reqwest::Client,
    session: &str,
    requests: Vec<reqwest::Request>,
) -> Vec<RouteProbe> {
    let mut probes = Vec::with_capacity(requests.len());
    for request in requests {
        probes.push(probe_request(http, session, request).await);
    }
    probes
}

async fn probe_request(
    http: &reqwest::Client,
    session: &str,
    request: reqwest::Request,
) -> RouteProbe {
    let route = probed_route(&request, session);
    let waiting_for = format!("{route} response and error body");
    let (status, error) = bounded(&waiting_for, async {
        let response = http
            .execute(request)
            .await
            .unwrap_or_else(|err| panic!("{route} could not reach the server: {err}"));
        let status = response.status();
        let error = if status.is_success() {
            None
        } else {
            Some(
                response
                    .json()
                    .await
                    .unwrap_or_else(|err| panic!("{route} returned no protocol error: {err}")),
            )
        };
        (status, error)
    })
    .await;
    RouteProbe {
        route,
        status,
        error,
    }
}

fn command_probe(
    http: &reqwest::Client,
    base: &str,
    session: &str,
    command: &RemoteCommand,
) -> reqwest::Request {
    http.post(format!("{base}/v1/sessions/{session}/{}", command.route()))
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(command.body().expect("encode a route probe"))
        .build()
        .expect("build a route probe")
}

/// Every route, ordered so each mutation's session precondition is stable.
///
/// Commands through `KillTask` leave the session idle. `Compact` then starts a
/// turn but consumes no inference script on this fresh log. An authorized probe
/// completes Prompt before issuing Steer, making both route validity and exact
/// script consumption independent of scheduler timing. A rejected probe starts
/// no work and needs no inference barrier.
async fn probe_every_route(
    http: &reqwest::Client,
    client: &RemoteClient,
    session: &str,
    mut inference: Option<(&InferenceObservation, &mut Attached)>,
) -> Vec<RouteProbe> {
    let base = client.base();
    let commands = [
        RemoteCommand::Cancel(CancelRequest::default()),
        RemoteCommand::Queue(QueueRequest {
            op: QueueOperation::Clear,
            agent: None,
        }),
        RemoteCommand::Settings(SettingsRequest {
            persist: Default::default(),
            agent: None,
            change: SessionSettings {
                thinking: Some("off".to_string()),
                ..SessionSettings::default()
            },
        }),
        RemoteCommand::Env(aj_wire::EnvRequest {
            key: "TOKEN".to_string(),
            value: Some("probe".to_string()),
        }),
        RemoteCommand::Tag(TagRequest {
            tag: "probe".to_string(),
        }),
        RemoteCommand::Archive(ArchiveRequest { archived: true }),
        RemoteCommand::Head(HeadRequest::entry("whatever".to_string())),
        RemoteCommand::KillTask(1),
        RemoteCommand::Compact(CompactRequest::default()),
        RemoteCommand::Prompt(PromptRequest {
            agent: None,
            input: PromptInput::Text {
                text: "hi".to_string(),
            },
        }),
        RemoteCommand::Steer(SteerRequest {
            text: "hi".to_string(),
            agent: None,
        }),
    ];
    let mut requests = vec![
        http.get(format!("{base}/v1/hello"))
            .build()
            .expect("build the hello probe"),
        http.get(format!("{base}/v1/sessions"))
            .build()
            .expect("build the session-list probe"),
        http.post(format!("{base}/v1/sessions"))
            .json(&CreateSessionRequest::default())
            .build()
            .expect("build the create probe"),
        http.get(format!(
            "{base}/v1/sessions/{session}/tasks/1/output?offset=0"
        ))
        .build()
        .expect("build the task-output probe"),
        http.get(format!("{base}/v1/sessions/{session}/tree"))
            .build()
            .expect("build the tree probe"),
        http.get(format!("{base}/v1/sessions/{session}/env"))
            .build()
            .expect("build the environment probe"),
        http.get(format!("{base}/v1/events"))
            .query(&[("session", session)])
            .build()
            .expect("build the event-stream probe"),
    ];
    for command in &commands {
        requests.push(command_probe(http, base, session, command));
    }

    let mut probes = Vec::with_capacity(requests.len());
    for request in requests {
        let probe = probe_request(http, session, request).await;
        if let Some((observation, attached)) = inference.as_mut() {
            let expected = match probe.route.as_str() {
                "POST /v1/sessions/{id}/prompt" => Some((1, "prompt reply")),
                "POST /v1/sessions/{id}/steer" => Some((2, "steer reply")),
                _ => None,
            };
            if probe.route == "POST /v1/sessions/{id}/compact" {
                // The compaction is a turn of a session that is not stored
                // yet, and a prompt cannot queue behind one. Let it end: it
                // says there is nothing to compact, then the session is idle.
                attached
                    .pump_until("the compaction's verdict", |frame| {
                        matches!(frame, Frame::Event { event, .. }
                            if matches!(event.known(), Some(AgentEvent::Notice { text, .. })
                                if text.starts_with("Nothing to compact")))
                    })
                    .await;
                finish_scripted_turn(attached).await;
            }
            if let Some((expected, reply)) = expected {
                // Earlier probes can leave idle states in the stream. Establish
                // this request's reply before waiting for its idle tail, so the
                // next route runs only after this inference has finished.
                attached
                    .pump_until("the route's scripted reply", |frame| {
                        let stored =
                            aj_app::test_support::stored_messages(std::slice::from_ref(frame));
                        stored.iter().any(|(agent, message)| {
                            *agent == AgentId::Main
                                && matches!(message.as_stored_wire(), Some(Message::Assistant(message))
                                    if message.content.iter().any(|part| matches!(part,
                                        AssistantContent::Text(text) if text.text == reply)))
                        })
                    })
                    .await;
                finish_scripted_turn(attached).await;
                observation.assert_attempts(expected);
            }
        }
        probes.push(probe);
    }
    probes
}

fn assert_route_census(probes: &[RouteProbe]) {
    assert_eq!(
        probes
            .iter()
            .map(|probe| probe.route.as_str())
            .collect::<Vec<_>>(),
        PROBED_ROUTES,
        "every registered request is probed once",
    );
}

fn assert_generic_forbidden(probe: &RouteProbe) {
    assert_eq!(
        probe.status,
        StatusCode::FORBIDDEN,
        "{} got {}",
        probe.route,
        probe.status,
    );
    let error = probe
        .error
        .as_ref()
        .unwrap_or_else(|| panic!("{} returned no protocol refusal", probe.route));
    assert_eq!(error.code, "forbidden", "{} got {error:?}", probe.route);
    assert_eq!(
        error.message, "this peer is not authorized",
        "{} exposed a peer-specific refusal",
        probe.route,
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rejected_peer_gets_403_on_every_route() {
    let http = reqwest::Client::new();
    let whois = FakeWhois::resolving(user_peer("intruder@github"));
    let (fixture, inferences) = Fixture::with_gate(
        IdentityGate::tailscale(["alice@github".to_string()], whois.resolver()),
        Vec::new(),
    )
    .await;
    // Created behind the gate's back, so a 403 cannot be mistaken for a 404.
    let session = fixture.host.create().await.expect("create a session");

    let probes = probe_every_route(&http, &fixture.client, &session, None).await;

    assert_route_census(&probes);
    for probe in &probes {
        assert_generic_forbidden(probe);
    }

    let fallback = http
        .get(format!(
            "{}/v1/not-a-registered-route",
            fixture.client.base()
        ))
        .build()
        .expect("build the router fallback probe");
    let fallback = probe_requests(&http, &session, vec![fallback]).await;
    assert_eq!(fallback[0].route, "GET /v1/not-a-registered-route");
    assert_generic_forbidden(&fallback[0]);

    assert!(
        !whois.asked().is_empty(),
        "the gate resolved the connection's peer",
    );
    assert!(
        whois.asked().iter().all(|peer| peer.ip().is_loopback()),
        "and it was handed the connection's real address: {:?}",
        whois.asked(),
    );
    fixture.shutdown().await;
    inferences.assert_consumed_exactly(0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_authorized_peer_reaches_every_route() {
    let http = reqwest::Client::new();
    let (fixture, inferences) = Fixture::with_gate(
        IdentityGate::tailscale(
            [],
            FakeWhois::resolving(tagged_peer(&[AJ_CONTROL_CAPABILITY])),
        ),
        vec![
            finalized_text_message("prompt reply"),
            finalized_text_message("steer reply"),
        ],
    )
    .await;
    let session = fixture.create().await;
    let mut attached = fixture.oracle(&session).await;

    attached.finish_idle_attach().await;
    let probes = probe_every_route(
        &http,
        &fixture.client,
        &session,
        Some((inferences.as_ref(), &mut attached)),
    )
    .await;

    assert_route_census(&probes);
    for probe in probes {
        let expected_error = match probe.route.as_str() {
            "GET /v1/sessions/{id}/tasks/1/output" | "POST /v1/sessions/{id}/tasks/1/kill" => {
                Some("unknown_task")
            }
            "POST /v1/sessions/{id}/head" => Some("unknown_entry"),
            _ => None,
        };
        match expected_error {
            None => assert!(
                probe.status.is_success(),
                "{} was refused by something other than its own merits: {:?}",
                probe.route,
                probe.error,
            ),
            Some(code) => {
                assert_eq!(
                    probe.status,
                    StatusCode::NOT_FOUND,
                    "{} got {:?}",
                    probe.route,
                    probe.error,
                );
                let error = probe.error.unwrap_or_else(|| {
                    panic!("{} succeeded instead of answering {code}", probe.route)
                });
                assert_eq!(error.code, code, "{} got {error:?}", probe.route);
            }
        }
    }
    fixture.shutdown().await;
    inferences.assert_consumed_exactly(2);
}

/// The allowlist handed to the real HTTP gate is the whole operator statement,
/// even when a subcommand divides its occurrences. Alice appears only in the
/// outer occurrence, so losing that occurrence turns this handshake into 403.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_peer_from_the_outer_global_allow_occurrence_can_connect() {
    let args = Args::try_parse_from([
        "aj",
        "--auth=tailscale",
        "--allow=alice@github,carol@github",
        "serve",
        "--allow",
        "bob@github",
        "--allow=dana@github,erin@github",
    ])
    .expect("serve arguments parse");
    let whois = FakeWhois::resolving(user_peer("alice@github"));
    let (fixture, inferences) = Fixture::with_gate(
        IdentityGate::tailscale(args.allow, whois.resolver()),
        Vec::new(),
    )
    .await;

    let hello = fixture.client.hello().await;
    let asked = whois.asked();
    fixture.shutdown().await;
    inferences.assert_consumed_exactly(0);

    hello.expect("the peer named only before serve reaches the real control port");
    assert!(
        asked.iter().any(|peer| peer.ip().is_loopback()),
        "the gate authorized the connection's real peer address",
    );
}

// ---------------------------------------------------------------------------
// Reducer equivalence
// ---------------------------------------------------------------------------

/// The core property: a client fed through the real HTTP stack lands on the
/// same state as one attached in process to the same host.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: remote catch-up quiet window"
)]
async fn an_http_client_converges_with_an_in_process_oracle() {
    for scenario in [CutScenario::ToolTurn, CutScenario::SubAgentTurn] {
        let fixture = Fixture::new(scenario.script()).await;
        let session = fixture.create().await;
        let mut oracle = fixture.oracle(&session).await;
        let mut remote = fixture.remote(&session).await;

        fixture.prompt(&session, "do the thing").await;
        oracle.settle().await;
        remote.settle().await;

        scenario.assert_completed(&oracle.canonical());
        assert_converged(&remote, &oracle, "a whole turn over http");
        fixture.shutdown().await;
    }
}

/// The task table is not replayable, so `caught_up` carries it. A joiner
/// that arrives after the task
/// started has to end up with the table a client that watched it start has,
/// and with the same launch cell: badge, structured body and wire content.
///
/// The launch's own `ToolExecutionEnd` is the only event that writes the
/// launch cell's body, so the two agree on it whichever side of that result
/// `TaskStart` lands on (the bash tool documents that race at its
/// registration site).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: remote catch-up quiet window"
)]
async fn a_joiner_takes_the_task_table_from_caught_up() {
    let fixture = Fixture::new(background_task_turn()).await;
    let session = fixture.create().await;
    let mut oracle = fixture.oracle(&session).await;
    oracle.finish_idle_attach().await;
    fixture.prompt(&session, "background something").await;
    finish_status_turn(&mut oracle).await;
    oracle.settle_main_idle().await;
    assert_eq!(
        oracle.canonical().tasks.len(),
        1,
        "the oracle watched the task start",
    );

    let mut joiner = fixture.remote(&session).await;
    joiner.settle_main_idle().await;

    assert_eq!(
        joiner.chat.tasks().len(),
        1,
        "the joiner's table came from caught_up: a backfill carries no task events",
    );
    let launch = joiner
        .canonical()
        .agent(AgentId::Main)
        .expect("a main transcript")
        .entries
        .iter()
        .find_map(|entry| match entry {
            CanonicalEntry::Tool { task, details, .. } => Some((*task, details.clone())),
            _ => None,
        })
        .expect("the launch cell");
    assert_eq!(
        launch.0,
        Some(1),
        "the table on caught_up badged the joiner's launch cell",
    );
    assert_eq!(
        launch.1.as_ref().map(|details| &details["task_id"]),
        Some(&serde_json::json!(1)),
        "and the persisted details name the task too",
    );
    assert_converged(&joiner, &oracle, "a joiner with a live background task");
    fixture.shutdown().await;
}

/// A mid-session joiner learns the active settings from the attach `state`
/// frame, which is their only carrier: no projected event names them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: remote catch-up quiet window"
)]
async fn a_mid_session_joiner_sees_the_active_settings() {
    let fixture = Fixture::new(vec![finalized_text_message("answered")]).await;
    let session = fixture.create().await;
    let mut oracle = fixture.oracle(&session).await;
    fixture.prompt(&session, "hi").await;
    oracle.settle().await;

    fixture
        .settings(
            &session,
            SessionSettings {
                thinking: Some("high".to_string()),
                ..SessionSettings::default()
            },
        )
        .await
        .expect("the change applies");
    oracle.settle().await;

    let mut joiner = fixture.remote(&session).await;
    joiner.settle().await;

    let footer = joiner
        .canonical()
        .agent(AgentId::Main)
        .expect("a main transcript")
        .settings
        .clone()
        .expect("the joiner's footer settings");
    assert_eq!(
        footer.thinking, "high",
        "the joiner renders the session's live settings, not its own defaults",
    );
    assert_converged(&joiner, &oracle, "settings visibility for a joiner");
    fixture.shutdown().await;
}

/// Deterministic distinct cut positions, drawn from a fixed seed so a failure
/// reproduces.
fn cuts(seed: u64, frames: usize, count: usize) -> Vec<usize> {
    let frames = frames.max(1);
    let mut state = seed;
    let mut cuts = Vec::with_capacity(count);
    while cuts.len() < count.min(frames) {
        // A plain LCG: reproducibility is the whole requirement here.
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        let pick = usize::try_from(state >> 33).unwrap_or(0) % frames;
        if !cuts.contains(&pick) {
            cuts.push(pick);
        }
    }
    cuts
}

/// The provider a cut test runs, streaming in small chunks so the cut can
/// land inside a message as well as between two.
fn cut_provider(script: Vec<AssistantMessage>) -> Arc<ScriptedProvider> {
    scripted(script, 1, Duration::from_millis(2))
}

/// One run of the cut sweep: the turn the session runs, and what the host
/// does while the client is away.
#[derive(Clone, Copy, Debug)]
enum CutScenario {
    /// A tool turn: the plain case.
    ToolTurn,
    /// A turn with a sub-agent in it, whose bracketing is the part a suffix
    /// projection has to get right.
    SubAgentTurn,
    /// A tool turn, then, while the client is cut, a compact that finds
    /// nothing to compact and a second turn behind it.
    ///
    /// The compact is a turn like any other (the host drives it through the
    /// same turn machinery) and its one-line notice is the cleanest
    /// reliable-transient the product raises: it appends no log entry, so
    /// no backfill can regenerate it and the client that was away has no
    /// way back to it. This is the run that makes the convergent tier
    /// load-bearing rather than assumed.
    ///
    /// The second turn is what puts durable rows *behind* the notice, so
    /// the two folds disagree on where every one of them sits and the
    /// mask's renumbering is exercised rather than assumed too. Its
    /// sub-agent box is a recorded location, which is the thing that
    /// renumbering exists for.
    NoticeWhileAway,
}

impl CutScenario {
    fn script(self) -> Vec<AssistantMessage> {
        match self {
            Self::ToolTurn => tool_turn(),
            Self::SubAgentTurn => sub_agent_turn(),
            Self::NoticeWhileAway => {
                let mut script = tool_turn();
                script.extend(sub_agent_turn());
                script
            }
        }
    }

    /// Independent expected transcript content keeps two equally broken
    /// folds from satisfying the convergence comparison.
    fn assert_completed(self, state: &CanonicalState) {
        let (answers, tools): (&[&str], &[&str]) = match self {
            Self::ToolTurn => (&["let me check the list", "nothing on it"], &["get_goal"]),
            Self::SubAgentTurn => (&["delegating that", "nothing to report"], &[]),
            Self::NoticeWhileAway => (
                &[
                    "let me check the list",
                    "nothing on it",
                    "delegating that",
                    "nothing to report",
                ],
                &["get_goal"],
            ),
        };
        assert_eq!(
            assistant_texts(state),
            answers,
            "the completed answers appear in order"
        );
        assert_eq!(main_tools(state), tools, "the completed turn's tool cells");
        assert!(state.running.is_empty(), "no spinner outlives the turn");
        if matches!(self, Self::SubAgentTurn | Self::NoticeWhileAway) {
            assert_eq!(sub_box(state, 1), (SubAgentStatus::Done, true));
            let child = state
                .agent(AgentId::Sub(1))
                .expect("the child's transcript");
            assert!(
                child.entries.iter().any(|entry| matches!(entry,
                    CanonicalEntry::Assistant { finalized: true, message, .. }
                        if message["content"].as_array().is_some_and(|blocks|
                            blocks.iter().any(|block| block["text"] == "the sub found nothing"))
                )),
                "the child retains its completed report"
            );
        }
    }

    /// What the session does between the cut and the re-attach.
    ///
    /// The session is idle here (the caller settled the oracle first),
    /// which is what lets the compact command through: the host refuses one
    /// while a turn is running.
    async fn while_away(self, fixture: &Fixture, session: &str, oracle: &mut Attached) {
        let Self::NoticeWhileAway = self else { return };
        let outcome = fixture
            .client
            .command(session, &RemoteCommand::Compact(CompactRequest::default()))
            .await
            .expect("a compact on an idle session");
        assert!(matches!(outcome, CommandOutcome::Accepted));
        finish_scripted_turn(oracle).await;

        // What the compact did, not just that it did something: a compact
        // that found work would summarize instead, and this run needs the
        // notice.
        let state = oracle.canonical();
        let raised = unbacked_notices(state.agent(AgentId::Main).expect("a main transcript"));
        assert!(
            matches!(raised.as_slice(), [text] if text.starts_with("Nothing to compact")),
            "the compact raised the nothing-to-compact notice and nothing else: {raised:?}",
        );

        fixture.prompt(session, "and one more thing").await;
        finish_scripted_turn(oracle).await;
    }
}

/// These scripts have no background work or queued continuations. Their live
/// idle state follows the turn's transcript events, so it is the completion
/// boundary, not a period of transport silence. The client must have consumed
/// its attach block before the command starts.
async fn finish_scripted_turn(client: &mut Attached) {
    client
        .pump_until("the scripted turn to finish", |frame| {
            matches!(
                frame,
                Frame::State {
                    opens_block: false,
                    working: false,
                    ..
                }
            )
        })
        .await;
}

/// What one cut run proved, so a sweep of runs that proved nothing fails
/// instead of passing quietly.
struct CutRun {
    /// The cut left the client short of the oracle's durable position,
    /// which is what makes a cut worth anything: a cut past the turn's last
    /// durable entry converges trivially.
    interrupted: bool,
    /// The client came back without a transient-only row the oracle holds,
    /// which is the case only the convergent tier can be held to.
    missed_a_transient: bool,
}

/// Cut the stream after `cut` live frames, re-attach with the cursor the fold
/// committed, and require convergence with the oracle.
async fn converges_after_a_cut(scenario: CutScenario, cut: usize) -> CutRun {
    let fixture = Fixture::with_provider(cut_provider(scenario.script())).await;
    let session = fixture.create().await;
    let mut oracle = fixture.oracle(&session).await;
    let mut remote = fixture.remote(&session).await;
    oracle.finish_idle_attach().await;
    remote.finish_idle_attach().await;
    fixture.prompt(&session, "do the thing").await;

    let folded = remote.pump_frames(cut).await;
    remote.cut();
    let interrupted = remote.client.cursor().map(|cursor| cursor.seq);
    finish_scripted_turn(&mut oracle).await;
    scenario.while_away(&fixture, &session, &mut oracle).await;
    let complete = oracle.client.cursor().map(|cursor| cursor.seq);
    remote.reattach().await;
    // Finished sub-agents' lifecycle repair frames follow caught_up, so the
    // attach block alone is not the end of the client's catch-up work.
    remote.finish_idle_attach().await;

    scenario.assert_completed(&oracle.canonical());
    assert_converged_across_a_cut(&remote, &oracle, &format!("a cut after {folded} frames"));
    let run = CutRun {
        interrupted: interrupted < complete,
        missed_a_transient: !missed_transients(&remote.canonical(), &oracle.canonical()).is_empty(),
    };
    fixture.shutdown().await;
    run
}

/// The transient-only rows `oracle` holds that `remote` came back without.
///
/// Read off the *full* form on both sides, which is the point: it is what
/// the convergent tier masked away, and a sweep that never produces one
/// never exercised the mask.
fn missed_transients(remote: &CanonicalState, oracle: &CanonicalState) -> Vec<CanonicalEntry> {
    let mut missed = Vec::new();
    for agent in &oracle.agents {
        // Taken from `held` as they match, so an oracle holding two
        // identical notices where the client came back with one still
        // reports the one it lost.
        let mut held = remote
            .agent(agent.agent)
            .map(transients)
            .unwrap_or_default();
        for entry in transients(agent) {
            match held.iter().position(|candidate| *candidate == entry) {
                Some(index) => {
                    held.remove(index);
                }
                None => missed.push(entry.clone()),
            }
        }
    }
    missed
}

/// One agent's transient-only rows: exactly what the convergent tier masks.
fn transients(agent: &CanonicalAgent) -> Vec<&CanonicalEntry> {
    agent
        .entries
        .iter()
        .filter(|entry| entry.is_transient_only())
        .collect()
}

/// The text of every notice in `agent`'s transcript that no log entry
/// backs.
///
/// Spelled out rather than read through
/// [`CanonicalEntry::is_transient_only`] on purpose: a run asserts with
/// this that its own fixture reached the state it needs, so it has to keep
/// answering even when the mask that predicate drives is the thing under
/// suspicion.
fn unbacked_notices(agent: &CanonicalAgent) -> Vec<&str> {
    agent
        .entries
        .iter()
        .filter_map(|entry| match entry {
            CanonicalEntry::Notice {
                text, entry: None, ..
            } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

/// What a sweep's runs proved between them.
struct CutTally {
    runs: usize,
    interrupted: usize,
    missed_a_transient: usize,
}

/// Run `count` seeded cuts of `scenario`, tallying what they proved.
async fn sweep(scenario: CutScenario, seed: u64, count: usize) -> CutTally {
    // How many live frames one turn produces, so the cuts land inside it.
    // Counted against the same provider the cut runs use, since a chunked
    // stream is what makes the frame count what it is.
    let frames = {
        let fixture = Fixture::with_provider(cut_provider(scenario.script())).await;
        let session = fixture.create().await;
        let mut remote = fixture.remote(&session).await;
        remote.finish_idle_attach().await;
        fixture.prompt(&session, "do the thing").await;
        let mut count = 0;
        let mut durable = false;
        remote
            .pump_until("the turn to finish", |frame| {
                count += 1;
                durable |= frame.durable_seq().is_some();
                matches!(
                    frame,
                    Frame::State {
                        opens_block: false,
                        working: false,
                        ..
                    }
                )
            })
            .await;
        assert!(durable, "the calibration observed durable turn history");
        let first_turn = match scenario {
            CutScenario::NoticeWhileAway => CutScenario::ToolTurn,
            other => other,
        };
        first_turn.assert_completed(&remote.canonical());
        fixture.shutdown().await;
        count
    };

    let mut tally = CutTally {
        runs: 0,
        interrupted: 0,
        missed_a_transient: 0,
    };
    for cut in cuts(seed, frames, count) {
        let run = converges_after_a_cut(scenario, cut).await;
        tally.runs += 1;
        tally.interrupted += usize::from(run.interrupted);
        tally.missed_a_transient += usize::from(run.missed_a_transient);
    }
    tally
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: generated reconnect cut sweep"
)]
async fn tool_turn_stream_cuts_at_seeded_boundaries_converge() {
    let tally = sweep(CutScenario::ToolTurn, 0x5eed_1234_9abc_def0, 6).await;
    assert!(
        tally.interrupted > 0,
        "every cut landed past the turn's last durable entry, which proves nothing",
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: generated reconnect cut sweep"
)]
async fn sub_agent_stream_cuts_at_seeded_boundaries_converge() {
    let tally = sweep(CutScenario::SubAgentTurn, 0x1234_5678_9abc_def0, 4).await;
    assert!(
        tally.interrupted > 0,
        "every sub-agent cut landed past the turn's last durable entry",
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: generated reconnect cut sweep"
)]
async fn stream_cuts_converge_without_replaying_notices_raised_while_away() {
    let tally = sweep(CutScenario::NoticeWhileAway, 0x0bad_c0de_9abc_def0, 4).await;
    assert!(
        tally.interrupted > 0,
        "every notice-run cut landed past the turn's last durable entry",
    );
    assert!(
        tally.missed_a_transient > 0,
        "{} of {} runs came back missing a transient the oracle held, so the \
         convergent tier masked nothing and this sweep measures nothing",
        tally.missed_a_transient,
        tally.runs,
    );
}

/// The named sharp edge: the connection dies between a tool's
/// `ToolExecutionEnd` and the durable `MessageEnd` of its result entry, so
/// the client holds a finished cell whose log entry it never saw.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: remote catch-up quiet window"
)]
async fn a_cut_between_a_tool_end_and_its_durable_message_converges() {
    let fixture = Fixture::new(tool_turn()).await;
    let session = fixture.create().await;
    let mut oracle = fixture.oracle(&session).await;
    let mut remote = fixture.remote(&session).await;
    fixture.prompt(&session, "check the goal").await;

    remote
        .pump_until("the tool call to end", |frame| {
            matches!(frame, Frame::Event { event, .. }
                if matches!(event.known(), Some(AgentEvent::ToolExecutionEnd { .. })))
        })
        .await;
    remote.cut();

    oracle.settle().await;
    remote.reattach().await;
    remote.settle().await;

    CutScenario::ToolTurn.assert_completed(&oracle.canonical());
    assert_converged(&remote, &oracle, "a cut on the tool-end boundary");
    fixture.shutdown().await;
}

/// The named sharp edge: the connection dies with a tool call and a sub-agent
/// both in flight. The re-attach must not duplicate the tool cell (its
/// arguments live nowhere else, so quiesce keeps the cell and the backfill
/// cannot regenerate it) and must not leave either spinner stuck.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: remote catch-up quiet window"
)]
async fn a_cut_with_a_tool_and_a_sub_agent_running_converges() {
    use aj_models::streaming::AssistantMessageEvent;
    use futures::StreamExt;

    let mut bash = BashGate::new().await;
    let command = bash.command();
    let (provider, received) = HeldChildProvider::new(running_tool_and_sub_turn(
        "the sub reporting back",
        &command,
    ));
    let fixture = Fixture::build(provider, IdentityGate::local(), Duration::from_secs(30)).await;
    let session = fixture.create().await;
    let mut oracle = fixture.oracle(&session).await;
    let mut remote = fixture.remote(&session).await;
    fixture.prompt(&session, "do both").await;

    bash.wait_until_blocked().await;
    let mut child = bounded("the child inference", received)
        .await
        .expect("the child requested its report");
    loop {
        let event = bounded("the child's first text delta", child.source.next())
            .await
            .expect("the child's report contains text");
        let started = matches!(event, AssistantMessageEvent::TextDelta { .. });
        child.output.push(event);
        if started {
            break;
        }
    }

    // Both gates remain held until the re-attach assertions finish.
    remote
        .pump_until("the slow tool call to start", |frame| {
            matches!(frame, Frame::Event { event, .. }
                if matches!(event.known(),
                    Some(AgentEvent::ToolExecutionStart { call_id, .. })
                        if call_id == "call-slow"))
        })
        .await;
    remote.cut();
    remote.reattach().await;

    let state = remote.canonical();
    let cells = running_cells(&state, "call-slow");
    assert_eq!(
        cells.len(),
        1,
        "the re-attach neither dropped the running cell nor added a second: {state:?}",
    );
    assert_eq!(
        cells[0],
        serde_json::json!({"command": command, "description": "slow"}),
        "quiesce kept the cell's arguments, which no backfill can regenerate",
    );
    assert_eq!(
        sub_box(&state, 1),
        (SubAgentStatus::Running, false),
        "the sub-agent's bracket is still open and its clock still running",
    );

    while let Some(event) = bounded("the rest of the child's report", child.source.next()).await {
        child.output.push(event);
    }
    oracle
        .pump_until("the sub-agent to conclude", |frame| {
            commits(frame, ends_a_run)
        })
        .await;
    bash.release().await;
    oracle.settle().await;
    remote.settle().await;

    let state = remote.canonical();
    assert!(
        state.running.is_empty(),
        "no spinner outlived the work: {:?}",
        state.running,
    );
    assert_eq!(
        sub_box(&state, 1).0,
        SubAgentStatus::Done,
        "the sub-agent's box concluded",
    );
    assert!(
        running_cells(&state, "call-slow").is_empty(),
        "and the slow call finished: {state:?}",
    );
    assert_converged(&remote, &oracle, "a cut with a tool and a sub in flight");
    fixture.shutdown().await;
}

/// The named sharp edge: a background task that ended while the client was
/// away reads as ended from the re-attach's `caught_up` alone. Its `TaskEnd` is
/// reliable-transient and went to no stream, and a block carries no task
/// events, so the table on `caught_up` is the only thing that can say so.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: remote catch-up quiet window"
)]
async fn a_task_that_ended_while_away_reads_as_ended_from_caught_up() {
    let mut script = background_task_turn();
    // The kill's task notification wakes the agent for one more turn.
    script.push(finalized_text_message("noted the kill"));
    let fixture = Fixture::new(script).await;
    let session = fixture.create().await;
    let mut remote = fixture.remote(&session).await;
    remote.finish_idle_attach().await;
    fixture.prompt(&session, "background something").await;
    finish_status_turn(&mut remote).await;
    remote.settle_main_idle().await;
    let task = remote
        .chat
        .tasks()
        .iter()
        .find(|(_, task)| task.status == aj_agent::tool::TaskStatus::Running)
        .map(|(id, _)| *id)
        .expect("the client saw the task start");
    let cursor = remote.client.cursor().expect("a committed cursor");
    remote.cut();

    let registry = fixture
        .host
        .local_handles(&session)
        .await
        .expect("live session")
        .task_registry;
    fixture
        .client
        .command(&session, &RemoteCommand::KillTask(task))
        .await
        .expect("the kill is accepted");
    let ended = bounded("the task to end", registry.wait_terminal(task))
        .await
        .expect("the task is registered");

    let block = remote.reattach().await;
    assert_eq!(
        remote.client.cursor().map(|cursor| cursor.epoch),
        Some(cursor.epoch),
        "a same-epoch re-attach, which keeps the client's state",
    );
    assert!(
        !block
            .iter()
            .any(|frame| matches!(frame, Frame::Event { event, .. }
            if matches!(event.known(), Some(AgentEvent::TaskEnd { .. })))),
        "the block carried the task's end as an event, so caught_up is not what \
         this measures",
    );
    assert_eq!(
        remote.chat.tasks().get(&task).map(|task| task.status),
        Some(ended),
        "the task reads as ended the moment the block lands",
    );
    fixture.shutdown().await;
}

/// Answers the first inference from its script and leaves every later one
/// open, so the turn that asked stays in it until it is cancelled. Each
/// open one is handed to the test.
struct HoldsAfterFirst {
    first: Arc<ScriptedProvider>,
    calls: AtomicUsize,
    held: tokio::sync::mpsc::UnboundedSender<AssistantMessageEventStream>,
}

impl Provider for HoldsAfterFirst {
    fn stream(
        &self,
        model: &ModelInfo,
        context: &Context,
        options: &StreamOptions,
    ) -> AssistantMessageEventStream {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            return self.first.stream(model, context, options);
        }
        let stream = AssistantMessageEventStream::new();
        stream.push(aj_models::streaming::AssistantMessageEvent::Start {
            partial: finalized_text_message(""),
        });
        let _ = self.held.send(stream.clone());
        stream
    }

    fn stream_simple(
        &self,
        model: &ModelInfo,
        context: &Context,
        options: &SimpleStreamOptions,
    ) -> AssistantMessageEventStream {
        self.stream(model, context, &options.base)
    }
}

/// The footer row a client with this chat model draws.
fn footer_row(chat: &mut ChatState) -> String {
    use std::cell::RefCell;
    use std::rc::Rc;

    let styles = crate::transcript::TranscriptStyles::from_theme(
        &aj_app::theme::Theme::bundled_dark_with_mode(aj_app::theme::ColorMode::Truecolor),
        crate::terminal::TerminalCaps::default(),
    );
    // The footer shares the model it draws. The fold owns it here, so it is
    // lent for the draw and taken back.
    let shared = Rc::new(RefCell::new(std::mem::replace(
        chat,
        ChatState::new(settings()),
    )));
    let mut footer = crate::footer::FooterLine::new(
        Rc::clone(&shared),
        Rc::default(),
        Rc::new(styles),
        "/work".into(),
    );
    let surface = vaxis::vxfw::Widget::draw(&mut footer, &crate::test_support::draw_ctx(120, None));
    drop(footer);
    let Ok(lent) = Rc::try_unwrap(shared) else {
        panic!("the footer was the model's only other holder");
    };
    *chat = lent.into_inner();
    crate::test_support::rows(&surface).join("\n")
}

/// The footer counts the task notifications that wait for the viewed agent,
/// and counts the same in process and over HTTP: for a client that watches
/// the task end, for one that was away and re-attaches, and for one that
/// attaches afterwards. The count is host state no entry holds, so each of
/// them has it from a `state` frame alone.
///
/// The main agent's turn was cancelled, so it waits for the user and the
/// task's end starts no turn for it. That is when a notification waits for
/// long, and it is what keeps it waiting here while the clients look.
#[tokio::test]
async fn the_footer_counts_waiting_task_notifications_locally_and_remotely() {
    const WAITING: &str = "1 notice pending";
    let state_after_turn = |frame: &Frame| {
        matches!(
            frame,
            Frame::State {
                opens_block: false,
                working: false,
                ..
            }
        )
    };
    let waits = |wanted: bool| {
        move |frame: &Frame| {
            matches!(frame, Frame::State { opens_block: false, task_notifications, .. }
                if task_notifications.is_empty() != wanted)
        }
    };

    let (held, mut inferences) = tokio::sync::mpsc::unbounded_channel();
    let provider = Arc::new(HoldsAfterFirst {
        first: scripted(vec![background_task_turn().remove(0)], 0, Duration::ZERO),
        calls: AtomicUsize::new(0),
        held,
    });
    let fixture = Fixture::build(provider, IdentityGate::local(), Duration::from_secs(30)).await;
    let session = fixture.create().await;
    let local = || Transport::Local(fixture.host.clone());
    let remote = || Transport::Remote(fixture.client());
    let mut watching = [
        Attached::attach(local(), &session).await,
        Attached::attach(remote(), &session).await,
    ];
    let mut away = [
        Attached::attach(local(), &session).await,
        Attached::attach(remote(), &session).await,
    ];

    // The turn starts the command and asks again. Cancelled there, the
    // main agent waits for the user and the command runs on.
    fixture.prompt(&session, "background something").await;
    let _open = bounded("the turn's second inference", inferences.recv()).await;
    fixture
        .client
        .command(&session, &RemoteCommand::Cancel(CancelRequest::default()))
        .await
        .expect("the cancel is accepted");
    for client in watching.iter_mut().chain(&mut away) {
        client
            .pump_until("the cancelled turn's end", state_after_turn)
            .await;
        assert!(
            !footer_row(&mut client.chat).contains("pending"),
            "nothing waits while the command runs",
        );
    }
    let handles = fixture.host.local_handles(&session).await.unwrap();
    assert!(
        handles.journal.turn(AgentId::Main).waits_for_user(),
        "the cancelled main agent waits for the user",
    );
    let running = |(_, task): &(_, &aj_app::chat::TaskInfo)| {
        task.status == aj_agent::tool::TaskStatus::Running
    };
    let (task, _) = watching[0].chat.tasks().iter().find(running).unwrap();
    let task = *task;
    for client in &mut away {
        client.cut();
    }

    fixture
        .client
        .command(&session, &RemoteCommand::KillTask(task))
        .await
        .expect("the kill is accepted");
    for client in &mut watching {
        client
            .pump_until("the task's notification to wait", waits(true))
            .await;
    }
    assert!(
        !fixture.client.sessions().await.unwrap().sessions[0].working,
        "the task's end started a turn, which would take the notification",
    );
    assert!(inferences.try_recv().is_err(), "the model was asked");
    for client in &mut away {
        client.reattach().await;
    }
    let mut late = [
        Attached::attach(local(), &session).await,
        Attached::attach(remote(), &session).await,
    ];
    for clients in [&mut watching, &mut away, &mut late] {
        let [local, remote] = clients
            .each_mut()
            .map(|client| footer_row(&mut client.chat));
        assert!(local.ends_with(WAITING), "the local footer: {local}");
        assert_eq!(
            local, remote,
            "the remote footer shows what the local one does"
        );
    }

    // Continue starts the turn that takes the notification. It is an entry
    // from then on, and nothing waits.
    fixture
        .client
        .command(&session, &RemoteCommand::Continue)
        .await
        .expect("continue is accepted");
    for client in &mut watching {
        client
            .pump_until("the notification's delivery", waits(false))
            .await;
        assert!(
            !footer_row(&mut client.chat).contains("pending"),
            "a delivered notification no longer waits",
        );
    }
    fixture.shutdown().await;
}

/// A sub-agent's run ends while a client is away. The end is an entry in
/// the log, so the client's cursor covers it and the re-attach serves it like
/// any other entry: the box the client came back with is concluded by the
/// block, with the run's report.
///
/// The parent stays blocked on a slow command while the sub finishes, so the
/// end record is the only entry behind the cursor.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: remote catch-up quiet window"
)]
async fn a_reattach_serves_the_end_of_a_run_that_finished_while_away() {
    use futures::StreamExt;

    let mut bash = BashGate::new().await;
    let command = bash.command();
    let (provider, received) =
        HeldChildProvider::new(running_tool_and_sub_turn("done looking", &command));
    let fixture = Fixture::build(provider, IdentityGate::local(), Duration::from_secs(30)).await;
    let session = fixture.create().await;
    let mut oracle = fixture.oracle(&session).await;
    let mut remote = fixture.remote(&session).await;
    fixture.prompt(&session, "do both").await;
    bash.wait_until_blocked().await;
    // The tool-start event must precede the child's last durable entry, so
    // the cut retains the running cell and its arguments without a backfill.
    let mut child = bounded("the child inference", received)
        .await
        .expect("the child requested its report");
    while let Some(event) = bounded("the child's report", child.source.next()).await {
        child.output.push(event);
    }

    // Up to the usage update trailing the sub-agent's assistant message, which
    // is its last durable entry and the last event that entry projects. So the
    // client has applied everything the log holds, and holds the entry back
    // from its committed cursor only because a trailing event might follow it.
    let held = remote
        .pump_until("the sub-agent's response", |frame| {
            commits(frame, |entry| {
                let response = matches!(
                    &entry.entry,
                    aj_session::LogEntryKind::Message { message }
                        if matches!(message.as_stored_wire(), Some(Message::Assistant(_)))
                );
                response && entry.agent() == Some(AgentId::Sub(1))
            })
        })
        .await;
    remote.cut();
    // The host may already have said that the sub-agent no longer runs,
    // so the box can read as its last response left it. What the client
    // does not hold is the run's end.
    assert!(
        !held.iter().any(|frame| commits(frame, ends_a_run)),
        "the run has no end when the connection dies",
    );

    // The sub concludes while this client is away.
    oracle
        .pump_until("the sub-agent to conclude", |frame| {
            commits(frame, ends_a_run)
        })
        .await;

    let cursor = remote.client.cursor().expect("a committed cursor");
    let block = remote.reattach_at(Some(cursor)).await;

    let served_end = block
        .iter()
        .any(|frame| frame.durable_seq().is_some() && commits(frame, ends_a_run));
    assert!(
        served_end,
        "the run's end is an entry of the suffix: {block:?}"
    );
    assert_eq!(
        sub_box(&remote.canonical(), 1).0,
        SubAgentStatus::Done,
        "which concluded the box the client came back with: {block:?}",
    );
    let state = remote.canonical();
    let cells = running_cells(&state, "call-slow");
    assert_eq!(cells.len(), 1, "the parent stayed blocked: {state:?}");
    assert_eq!(
        cells[0],
        serde_json::json!({"command": command, "description": "slow"}),
        "the blocked tool retains its exact arguments",
    );
    bash.release().await;
    oracle.settle().await;
    remote.settle().await;
    assert_converged(&remote, &oracle, "a sweep over a box open across the gap");
    fixture.shutdown().await;
}

/// A head switch mints a fresh epoch, so a client that has not re-attached
/// drops everything the new branch produces. Once it does
/// re-attach, the full backfill lands it where a client that only ever saw
/// the new branch is.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: remote catch-up quiet window"
)]
async fn frames_from_a_stale_epoch_are_dropped_until_a_reattach() {
    let fixture = Fixture::new(vec![
        finalized_text_message("first answer"),
        finalized_text_message("second answer"),
        finalized_text_message("third answer"),
    ])
    .await;
    let session = fixture.create().await;
    let mut remote = fixture.remote(&session).await;
    fixture.prompt(&session, "one").await;
    remote.settle().await;
    // Capture the first turn's head before another turn extends the branch.
    let target = {
        let handles = fixture
            .host
            .local_handles(&session)
            .await
            .expect("live session");
        let log = handles.log.lock().await;
        log.head().cloned().expect("the first turn's head")
    };
    fixture.prompt(&session, "two").await;
    remote.settle().await;

    fixture
        .client
        .command(
            &session,
            &RemoteCommand::Head(HeadRequest::entry(target.clone())),
        )
        .await
        .expect("a head switch on an idle session");
    remote
        .pump_until("the reset frame", |frame| {
            matches!(frame, Frame::Reset { .. })
        })
        .await;
    assert!(
        remote.client.needs_reattach(),
        "a reset leaves the client owing a re-attach",
    );
    let before = remote.canonical();

    // A whole turn under the new epoch, which this client must not apply.
    let mut fresh = fixture.remote(&session).await;
    fixture.prompt(&session, "three").await;
    fresh.settle().await;
    remote.settle().await;
    assert_canonical_eq(
        &remote.canonical(),
        &before,
        "every frame of the new epoch was dropped",
    );

    // The stale cursor is still safe to offer: the server decides what it can
    // serve from it, and here that is everything.
    remote.reattach().await;
    remote.settle().await;
    assert_converged(&remote, &fresh, "a full backfill under the new epoch");
    assert_eq!(
        remote.client.cursor().map(|cursor| cursor.epoch),
        fresh.client.cursor().map(|cursor| cursor.epoch),
        "the client adopted the epoch of the block it was served",
    );
    fixture.shutdown().await;
}

#[tokio::test]
async fn foreground_interruption_resume_and_kill_are_equal_through_both_control_arms() {
    use aj_models::streaming::{AssistantMessageEvent, DoneReason};
    use aj_models::types::UserContent;

    // Each inference is held until the test supplies its result. Capturing the
    // context proves what the resumed child and waiting parent actually see.
    struct HeldProvider {
        calls: tokio::sync::mpsc::UnboundedSender<(Context, AssistantMessageEventStream)>,
    }

    impl Provider for HeldProvider {
        fn stream(
            &self,
            _model: &ModelInfo,
            context: &Context,
            _options: &StreamOptions,
        ) -> AssistantMessageEventStream {
            let stream = AssistantMessageEventStream::new();
            stream.push(AssistantMessageEvent::Start {
                partial: finalized_text_message(""),
            });
            self.calls.send((context.clone(), stream.clone())).unwrap();
            stream
        }

        fn stream_simple(
            &self,
            model: &ModelInfo,
            context: &Context,
            _options: &SimpleStreamOptions,
        ) -> AssistantMessageEventStream {
            self.stream(model, context, &StreamOptions::default())
        }
    }

    fn finish(stream: &AssistantMessageEventStream, message: AssistantMessage) {
        let reason = if message.stop_reason == StopReason::ToolUse {
            DoneReason::ToolUse
        } else {
            DoneReason::Stop
        };
        stream.push(AssistantMessageEvent::Done { reason, message });
    }

    async fn event_until(
        stream: &mut crate::control::Stream,
        predicate: impl Fn(&AgentEvent) -> bool,
    ) -> AgentEvent {
        bounded("the control lifecycle event", async {
            loop {
                match stream.recv().await {
                    ControlFrame::Frame(Frame::Event { event, .. }) => {
                        if let Some(event) = event.known()
                            && predicate(event)
                        {
                            return event.clone();
                        }
                    }
                    ControlFrame::Frame(_) => {}
                    ControlFrame::Lost(error) => panic!("control stream failed: {error}"),
                    ControlFrame::Closed => panic!("control stream closed"),
                }
            }
        })
        .await
    }

    fn has_user_text(context: &Context, expected: &str) -> bool {
        context.messages.iter().any(|message| {
            matches!(message, Message::User(message) if message.content.iter().any(|content| {
                matches!(content, UserContent::Text(text) if text.text == expected)
            }))
        })
    }

    for kill in [false, true] {
        let mut outcomes = Vec::new();
        for remote in [false, true] {
            let (calls, mut received) = tokio::sync::mpsc::unbounded_channel();
            let fixture = Fixture::build(
                Arc::new(HeldProvider { calls }),
                IdentityGate::local(),
                Duration::from_secs(30),
            )
            .await;
            let control = if remote {
                Control::remote(fixture.client())
            } else {
                Control::local(fixture.host.clone())
            };
            let session = control.create(None, None, None, None, None).await.unwrap();
            let mut events = control.attach_all(&[attach(&session)]).await.unwrap();
            control
                .command(
                    &session,
                    Command::Prompt {
                        agent: AgentId::Main,
                        content: vec![UserContent::text("delegate")],
                    },
                )
                .await
                .unwrap();
            let (_, parent) = bounded("parent inference", received.recv()).await.unwrap();
            finish(
                &parent,
                calling(
                    "delegating",
                    "call-sub",
                    "agent",
                    serde_json::json!({"task": "original assignment"}),
                ),
            );
            let (child_context, _held_child) =
                bounded("child inference", received.recv()).await.unwrap();
            assert!(has_user_text(&child_context, "original assignment"));
            let AgentEvent::AgentStart {
                agent_id: child, ..
            } = event_until(&mut events, |event| {
                matches!(
                    event,
                    AgentEvent::AgentStart {
                        agent_id: AgentId::Sub(_),
                        ..
                    }
                )
            })
            .await
            else {
                unreachable!()
            };
            control
                .command(
                    &session,
                    Command::Cancel {
                        agent: child.clone(),
                    },
                )
                .await
                .unwrap();
            event_until(&mut events, |event| {
                matches!(event, AgentEvent::AgentEnd { agent_id, assignment_pending: true, .. } if agent_id == &child)
            }).await;
            assert!(
                control
                    .sessions()
                    .await
                    .unwrap()
                    .sessions
                    .iter()
                    .find(|row| row.id == session)
                    .unwrap()
                    .working,
                "interrupting the foreground child must leave its parent working"
            );
            assert!(
                received.try_recv().is_err(),
                "interruption must not resolve the parent's agent call"
            );

            if kill {
                control
                    .command(
                        &session,
                        Command::KillAgent {
                            agent: child.clone(),
                        },
                    )
                    .await
                    .unwrap();
            } else {
                control
                    .command(
                        &session,
                        Command::Prompt {
                            agent: child.clone(),
                            content: vec![UserContent::text("resume instruction")],
                        },
                    )
                    .await
                    .unwrap();
                let (context, resumed) = bounded("resumed child inference", received.recv())
                    .await
                    .unwrap();
                assert!(has_user_text(&context, "original assignment"));
                assert!(has_user_text(&context, "resume instruction"));
                event_until(&mut events, |event| {
                    matches!(event, AgentEvent::AgentStart { agent_id, .. } if agent_id == &child)
                }).await;
                finish(
                    &resumed,
                    finalized_text_message("completed original report"),
                );
            }
            let (context, parent) = bounded("parent receives assignment outcome", received.recv())
                .await
                .unwrap();
            let results: Vec<_> = context
                .messages
                .iter()
                .filter_map(|message| match message {
                    Message::ToolResult(result) if result.tool_call_id == "call-sub" => {
                        Some(result)
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(
                results.len(),
                1,
                "the original delegation resolves exactly once"
            );
            let result = results[0];
            assert_eq!(result.tool_name, "agent");
            assert_eq!(result.is_error, kill);
            let text = result
                .content
                .iter()
                .filter_map(|content| match content {
                    UserContent::Text(text) => Some(text.text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            assert!(
                text.contains(if kill {
                    "cancelled"
                } else {
                    "completed original report"
                }),
                "{text}"
            );
            outcomes.push((result.is_error, text));
            finish(&parent, finalized_text_message("parent finished"));
            event_until(&mut events, |event| {
                matches!(
                    event,
                    AgentEvent::AgentEnd {
                        agent_id: AgentId::Main,
                        ..
                    }
                )
            })
            .await;
            fixture.shutdown().await;
            assert!(
                received.try_recv().is_err(),
                "no extra inference after assignment completion"
            );
        }
        assert_eq!(
            outcomes[0], outcomes[1],
            "local and remote parent results differ"
        );
    }
}

#[tokio::test]
async fn kill_agent_refuses_main_through_both_control_arms() {
    let mut refusals = Vec::new();
    let fixture = Fixture::new(Vec::new()).await;
    let session = fixture.create().await;
    for control in [
        Control::local(fixture.host.clone()),
        Control::remote(fixture.client()),
    ] {
        let err = control
            .command(
                &session,
                Command::KillAgent {
                    agent: AgentId::Main,
                },
            )
            .await
            .expect_err("main is not a kill target");
        assert!(err.mutation_refused(), "{err}");
        assert!(!err.unknown_endpoint(), "{err}");
        refusals.push(match err {
            ControlError::Host(error) => (error.code().to_string(), error.to_string()),
            ControlError::Remote(RemoteError::Status { code, message, .. }) => {
                (code.expect("protocol refusal code"), message)
            }
            other => panic!("unexpected refusal: {other}"),
        });
    }
    assert_eq!(refusals[0], refusals[1]);
    fixture.shutdown().await;
}

#[tokio::test]
async fn environment_reads_and_edits_are_equal_through_both_control_arms() {
    let fixture = Fixture::new(Vec::new()).await;
    let session = fixture.create().await;
    let controls = [
        Control::local(fixture.host.clone()),
        Control::remote(fixture.client()),
    ];
    controls[0]
        .command(
            &session,
            Command::Env {
                key: "UNCHANGED".to_string(),
                value: Some("keep".to_string()),
            },
        )
        .await
        .unwrap();
    let mut expected = BTreeMap::from([("UNCHANGED".to_string(), "keep".to_string())]);
    for control in &controls {
        for value in [
            Some("secret=value\nnext".to_string()),
            Some(String::new()),
            None,
        ] {
            control
                .command(
                    &session,
                    Command::Env {
                        key: "TOKEN".to_string(),
                        value: value.clone(),
                    },
                )
                .await
                .unwrap();
            match value {
                Some(value) => {
                    expected.insert("TOKEN".to_string(), value);
                }
                None => {
                    expected.remove("TOKEN");
                }
            }
            for reader in &controls {
                assert_eq!(reader.environment(&session, None).await.unwrap(), expected);
            }
        }
    }
    fixture.shutdown().await;
}

#[tokio::test]
async fn invalid_environment_requests_leave_the_map_unchanged() {
    let http = reqwest::Client::new();
    let fixture = Fixture::new(Vec::new()).await;
    let session = fixture.create().await;
    let control = Control::remote(fixture.client());
    control
        .command(
            &session,
            Command::Env {
                key: "TOKEN".to_string(),
                value: Some("keep".to_string()),
            },
        )
        .await
        .unwrap();
    let expected = control.environment(&session, None).await.unwrap();
    for body in [
        serde_json::json!({"key": "TOKEN", "vaule": "replace"}),
        serde_json::json!({"key": "TOKEN", "value": "replace", "agent": "main"}),
        serde_json::json!({"key": "TOKEN", "value": 3}),
        serde_json::json!({"key": "", "value": "replace"}),
        serde_json::json!({"key": "BAD=KEY", "value": "replace"}),
        serde_json::json!({"key": "TOKEN", "value": "bad\0value"}),
    ] {
        let response = http
            .post(format!(
                "{}/v1/sessions/{session}/env",
                fixture.server.url()
            ))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            response.json::<ErrorResponse>().await.unwrap().code,
            "invalid_request"
        );
        assert_eq!(
            control.environment(&session, None).await.unwrap(),
            expected,
            "{body}"
        );
    }
    fixture.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: remote catch-up quiet window"
)]
async fn a_busy_environment_edit_forwards_the_host_refusal() {
    let fixture = Fixture::with_provider(scripted(
        vec![finalized_text_message("a fairly long answer to stream")],
        1,
        Duration::from_millis(20),
    ))
    .await;
    let session = fixture.create().await;
    let mut remote = fixture.remote(&session).await;
    fixture.prompt(&session, "hi").await;
    remote
        .pump_until("Main to start working", |frame| {
            matches!(frame, Frame::State { working: true, .. })
        })
        .await;
    let control = Control::remote(fixture.client());
    let before = control.environment(&session, None).await.unwrap();
    let err = control
        .command(
            &session,
            Command::Env {
                key: "TOKEN".to_string(),
                value: Some("new".to_string()),
            },
        )
        .await
        .expect_err("busy edit refused");
    assert!(err.conflict(), "{err}");
    assert_eq!(control.environment(&session, None).await.unwrap(), before);
    remote.settle().await;
    fixture.shutdown().await;
}

#[tokio::test]
async fn a_host_without_historical_environment_reads_never_returns_the_live_map() {
    let app = axum::Router::new()
        .route(
            "/v1/sessions/session/env",
            axum::routing::get(|| async {
                axum::Json(BTreeMap::from([("CURRENT", "not historical")]))
            }),
        )
        .fallback(|| async {
            (
                StatusCode::NOT_FOUND,
                axum::Json(serde_json::json!({
                    "code": "unknown_endpoint", "message": "no such endpoint"
                })),
            )
        });
    let listener = tokio::net::TcpListener::bind(addr("127.0.0.1:0"))
        .await
        .unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let serving = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let control = Control::remote(RemoteClient::new(&url).unwrap());
    assert_eq!(
        control.environment("session", None).await.unwrap()["CURRENT"],
        "not historical"
    );
    assert!(
        control
            .environment("session", Some("message"))
            .await
            .unwrap_err()
            .unknown_endpoint()
    );
    serving.abort();
}

#[tokio::test]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: remote catch-up quiet window"
)]
async fn branch_context_and_environment_cross_both_control_adapters() {
    let fixture = Fixture::new(vec![finalized_text_message("original answer")]).await;
    let session = fixture.create().await;
    let controls = [
        Control::local(fixture.host.clone()),
        Control::remote(fixture.client()),
    ];
    controls[0]
        .command(
            &session,
            Command::Env {
                key: "BASE".into(),
                value: Some("inherited-secret".into()),
            },
        )
        .await
        .unwrap();
    let mut live = fixture.oracle(&session).await;
    fixture.prompt(&session, "original prompt").await;
    live.settle().await;
    let user_context = |chat: &ChatState| {
        chat.transcript(AgentId::Main)
            .unwrap()
            .entries()
            .iter()
            .find_map(|entry| {
                if let aj_app::chat::EntryKind::User(user) = &entry.kind {
                    Some((
                        user.message_id.clone().unwrap(),
                        user.branch_settings.clone().unwrap(),
                    ))
                } else {
                    None
                }
            })
            .unwrap()
    };
    let (message, recorded) = user_context(&live.chat);
    assert!(
        recorded.model.is_some(),
        "the live message carries recorded state"
    );
    assert!(
        !serde_json::to_string(&recorded)
            .unwrap()
            .contains("inherited-secret")
    );
    let replay = fixture.remote(&session).await;
    assert_eq!(user_context(&replay.chat), (message.clone(), recorded));
    controls[0]
        .command(
            &session,
            Command::Env {
                key: "BASE".into(),
                value: Some("current".into()),
            },
        )
        .await
        .unwrap();
    let before = serde_json::to_value(controls[0].tree(&session).await.unwrap()).unwrap();
    for control in &controls {
        assert_eq!(
            control.environment(&session, Some(&message)).await.unwrap(),
            BTreeMap::from([("BASE".into(), "inherited-secret".into())])
        );
        assert_eq!(
            control.environment(&session, None).await.unwrap()["BASE"],
            "current"
        );
        assert_eq!(
            serde_json::to_value(control.tree(&session).await.unwrap()).unwrap(),
            before
        );
        assert!(
            control
                .environment(&session, Some("missing/id"))
                .await
                .unwrap_err()
                .unknown_entry()
        );
    }
    for (control, verbosity) in controls.iter().zip(["high", "low"]) {
        control
            .command(
                &session,
                Command::Head {
                    target: aj_app::host::HeadTarget::Before(message.clone()),
                    changes: aj_wire::BranchChanges {
                        settings: SessionSettings {
                            verbosity: Some(verbosity.into()),
                            ..Default::default()
                        },
                        env: BTreeMap::from([
                            ("BASE".into(), None),
                            ("EMPTY".into(), Some(String::new())),
                        ]),
                        ..Default::default()
                    },
                },
            )
            .await
            .unwrap();
        assert_eq!(
            control.environment(&session, None).await.unwrap(),
            BTreeMap::from([("EMPTY".into(), String::new())])
        );
        assert_eq!(
            fixture
                .host
                .local_handles(&session)
                .await
                .unwrap()
                .run_config
                .lock()
                .unwrap()
                .settings()
                .verbosity,
            verbosity
        );
        assert_eq!(
            control.environment(&session, Some(&message)).await.unwrap()["BASE"],
            "inherited-secret"
        );
    }
    fixture.shutdown().await;
}

#[tokio::test]
async fn head_overrides_reject_non_branch_settings_without_switching() {
    let http = reqwest::Client::new();
    let fixture = Fixture::new(Vec::new()).await;
    let session = fixture.create().await;
    let control = Control::remote(fixture.client());
    control
        .command(
            &session,
            Command::Env {
                key: "KEEP".into(),
                value: Some("value".into()),
            },
        )
        .await
        .unwrap();
    let target = control.tree(&session).await.unwrap().head.unwrap();
    control
        .command(
            &session,
            Command::Env {
                key: "CURRENT".into(),
                value: Some("value".into()),
            },
        )
        .await
        .unwrap();
    let before = serde_json::to_value(control.tree(&session).await.unwrap()).unwrap();
    let env = control.environment(&session, None).await.unwrap();
    for settings in [
        serde_json::json!({"account":{"name":"pin"}}),
        serde_json::json!({"thinking_display":"full"}),
        serde_json::json!({"speed":"not a speed"}),
        serde_json::json!({"future":true}),
    ] {
        let response = http.post(format!("{}/v1/sessions/{session}/head", fixture.server.url()))
            .json(&serde_json::json!({"entry":target, "changes":{"settings":settings,"env":{"KEEP":null}}}))
            .send().await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{settings}");
        assert_eq!(
            response.json::<ErrorResponse>().await.unwrap().code,
            "invalid_request"
        );
        assert_eq!(
            serde_json::to_value(control.tree(&session).await.unwrap()).unwrap(),
            before
        );
        assert_eq!(control.environment(&session, None).await.unwrap(), env);
    }
    fixture.shutdown().await;
}
