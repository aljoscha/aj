//! The session host: N live sessions behind one attachment and command
//! interface.
//!
//! The local frontend and a network server are peers here. Both attach
//! through [`SessionHost::attach`] and mutate through
//! [`SessionHost::command`], so "there is no owner of a session beyond the
//! host process" holds by construction rather than by discipline. The layer
//! depends on no transport and no rendering backend: it produces
//! [`aj_wire::Frame`] values, which a server serializes unchanged and the
//! client fold ([`crate::client::SessionClient`]) applies unchanged.
//!
//! Three concerns, three modules: [`fanout`] owns the subscriber registry
//! and the delivery rules, [`live`] one live session's state, [`driver`]
//! the task that drives it. This module is the surface and the lifecycle.
//!
//! **Concurrency.** One journal serializes a session's commits. Each thread
//! has its own driver and a synchronous, thread-filtered subscription to
//! that ordered source. Frames remain ordered within each thread address,
//! while independent threads may progress concurrently. One session lock
//! covers every thread until all of its runtime owners have ended.
//!
//! **Locks.** A session reservation serializes its lifecycle, not its turns.
//! The registry lock only protects slots and installed runtime handles.
//! Drivers take the log, then session status, then the subscriber registry.
//! Only the log lock may cross an await in a driver. The other two are std mutexes, so holding one
//! across an await would make the driver's future non-`Send` and fail to
//! compile inside its spawned task, which is what keeps that rule mechanical
//! rather than a discipline. Both are only ever held to copy a few fields or
//! to push onto unbounded queues, so no await ever needs to happen under
//! them. The cold-directory cache in [`store`] holds one more, outside this
//! order: it is a strict leaf, taken only to read or replace a cache entry,
//! and nothing is ever acquired while it is held.

mod credentials;
pub(crate) mod driver;
mod fanout;
mod head;
mod live;
mod store;

use std::collections::{BTreeMap, HashMap};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use aj_agent::events::{AgentEvent, AgentId};
use aj_agent::tool::TaskId;
use aj_agent::{BoxError, SubAgentRegistry, TaskRegistry};
use aj_conf::{AgentEnv, Config, ConfigThinkingDisplay};
use aj_models::ThinkingConfig;
use aj_models::auth::AuthStorage;
use aj_models::registry::{ModelInfo, default_thinking_level, validate_thinking_level};
use aj_models::types::{Speed, UserContent};
use aj_models::{speed_from_name, thinking_config_from_name, verbosity_from_name};
use aj_session::{
    LockHolder, PersistenceFailure, ProjectSessions, SessionLock, SessionLog, ThreadRead,
    TurnState, normalize_tag, validate_session_env,
};
use aj_wire::{
    AgentQueue, Cursor, ForkPoint, Frame, Hello, MAX_HOST_NAME_BYTES, ModelSelection,
    PROTOCOL_VERSION, QueueState, SessionList, SessionSettings, SessionSummary, TaskSummary,
    TaskTable, normalize_host_name,
};
use chrono::{DateTime, Utc};
use tokio::sync::Mutex as TokioMutex;
use tokio::sync::mpsc::{Sender, unbounded_channel};
use tokio::sync::oneshot;
use tokio::task::{AbortHandle, JoinHandle};
use tokio_util::sync::CancellationToken;

use crate::host::driver::Driver;
use crate::host::live::{ReleaseOutcome, Request, ThreadRuntime, ThreadStatus, settings_of};
use crate::host::store::ColdSessions;
use crate::session::{SessionCore, SessionEntry, SessionSpec, SubAgentOverrides};
use crate::session_setup::{
    RestoreContext, RunConfigDefaults, RunConfigSnapshot, thinking_display_from_name,
    thinking_level_for,
};
use crate::settings::{ConfigLayers, PersistAction};

pub use fanout::Attachment;
use fanout::Fanout;

/// How long the list publisher coalesces directory changes before emitting
/// a frame, unless [`HostSetup::list_coalesce`] says otherwise.
/// Creation, materialization, tags and archive changes bypass this delay.
///
/// `last_seq` churns on every commit of a busy turn, and every frame
/// carries the whole directory to every subscriber, so a busy host pays for
/// each tick in proportion to its store. The cost of a longer tick is lag in
/// what only a row shows: a sidebar's working flag and unseen glyph may trail
/// the host by up to this much. A fresh subscriber gets its directory on attach.
/// An attached session is unaffected, since its `state` frames travel at
/// once.
pub const DEFAULT_LIST_COALESCE: Duration = Duration::from_secs(1);

/// How long a session stays live with nothing running and nobody attached
/// before the host releases it.
///
/// The tradeoff is resume cost against lock hold time. Shorter, and switching
/// away from a session and back re-resumes its whole log for nothing. Longer,
/// and another process in the same directory waits that much longer for a
/// session this one is done with, which is the failure this exists to fix.
pub const DEFAULT_IDLE_GRACE: Duration = Duration::from_secs(30);

/// The `error` frame code a session's stream carries when its session
/// log refused a write and the materialization ended over it. A client
/// re-asks for the session at once: the host opens it again from the store.
pub const PERSISTENCE_FAILED_CODE: &str = "persistence_failed";

/// Direct the client to reopen the session. The store holds it: a write
/// that would have created the session fails its action and ends nothing.
pub(crate) fn persistence_failure_message(failure: &PersistenceFailure) -> String {
    format!(
        "Could not save this session: {failure}. The session is stopped. Fix the problem, reopen \
         it, and retry the last action."
    )
}

/// File in the session store holding this store's stable host id.
///
/// It names the store, not the process: session ids are unique within a
/// store, which is what makes `<host_id>:<session_id>` globally unique. It
/// therefore lives next to the logs it identifies,
/// never in user-global state or the working directory.
const HOST_ID_FILE: &str = "host-id";

/// Why a host request could not be served.
///
/// Typed because callers branch on it: a network server maps the variants
/// onto HTTP statuses: 400 for [`Self::Invalid`], 404
/// for the unknown cases, 409 for [`Self::Conflict`], [`Self::Locked`] and
/// [`Self::Unsupported`], 500 for [`Self::Internal`]. (503 is the gateway's
/// alone: it means an upstream host is unreachable, which a host cannot say
/// about itself.)
#[derive(Debug, thiserror::Error)]
pub enum HostError {
    #[error("unknown session {0}")]
    UnknownSession(String),
    #[error("unknown thread {0}")]
    UnknownThread(aj_session::ThreadId),
    #[error("unknown background task {0}")]
    UnknownTask(TaskId),
    #[error("unknown log entry {0}")]
    UnknownEntry(String),
    /// The request is well formed but conflicts with the session's current
    /// state: a turn is running, background work is live, or a lifecycle mark
    /// names work the host has no mechanism to mutate.
    #[error("{reason}")]
    Conflict { reason: String },
    /// Another writer holds the session's advisory lock, so this host
    /// refuses to materialize it rather than grow a sibling thread in a
    /// shared log.
    ///
    /// The message names the holder when its lock file recorded one, because a
    /// user told "session in use" needs to know which process to go quit or
    /// detach. `None` when the record is missing or illegible,
    /// which an older build's lock file is.
    #[error("session {session} is held by {}", holder_name(holder))]
    Locked {
        session: String,
        holder: Option<LockHolder>,
    },
    /// The request is well formed and conflicts with nothing, but this host
    /// cannot serve it: a model it has no credentials for, a settings
    /// change for an agent that is not live. Deliberately not
    /// [`Self::Invalid`], because nothing about the request is malformed and
    /// a client retrying it verbatim against another host may well succeed.
    #[error("{0}")]
    Unsupported(String),
    /// The request is malformed: an empty prompt, a session named twice in
    /// one attach, an entry id whose role cannot be a head.
    #[error("{0}")]
    Invalid(String),
    #[error("internal host error: {0}")]
    Internal(#[source] BoxError),
}

/// Most log entries one history page covers, so one request cannot
/// materialize a whole long session in memory.
const MAX_HISTORY_PAGE: u64 = 4000;

impl HostError {
    /// The protocol code this failure travels as: in an error body, and in the
    /// `error` frame that refuses one session's attach.
    ///
    /// The vocabulary lives here, beside the failures it names, rather than in
    /// the HTTP layer, which maps the same variants onto statuses. A frame
    /// carries no status, so the two would otherwise have to agree by
    /// discipline.
    pub fn code(&self) -> &'static str {
        match self {
            Self::UnknownSession(_) => "unknown_session",
            Self::UnknownThread(_) => "unknown_thread",
            Self::UnknownTask(_) => "unknown_task",
            Self::UnknownEntry(_) => "unknown_entry",
            Self::Conflict { .. } => "conflict",
            Self::Locked { .. } => "locked",
            Self::Unsupported(_) => "unsupported",
            Self::Invalid(_) => "invalid_request",
            Self::Internal(_) => "internal",
        }
    }
}

/// Why a create did not deliver everything that was asked of it.
///
/// Creating the session is the operation that either happens or does not.
/// Applying a label and submitting a first prompt happen *after* the session
/// exists, so their failure cannot un-create it.
///
/// Typed because callers branch on the distinction, and on nothing finer: a
/// [`Self::Refused`] create did not happen, a [`Self::Incomplete`] one did.
/// What went wrong underneath is opaque, because no caller does anything
/// with it but show it.
#[derive(Debug, thiserror::Error)]
pub enum CreateError {
    /// Nothing was minted. The request was refused before a log existed, so
    /// it left no discoverable session behind.
    #[error(transparent)]
    Refused(#[from] HostError),
    /// The session was minted. See [`PartialCreate`].
    #[error(transparent)]
    Incomplete(#[from] PartialCreate),
}

/// A create that minted its session and could not apply everything asked of
/// it afterwards.
///
/// The session named exists, is live and is in the host's directory. The id
/// travels as a field rather than only in the message, because that is what
/// a caller acts on: it attaches the session and retries the step that did
/// not land, rather than creating a second session.
#[derive(Debug, thiserror::Error)]
#[error("session {session} created, first prompt not applied: {source}")]
pub struct PartialCreate {
    /// The session the create minted, which the caller acts on.
    pub session: String,
    #[source]
    source: BoxError,
}

impl PartialCreate {
    /// The first prompt was not taken, so the session is idle rather than
    /// working.
    fn prompt(session: String, source: HostError) -> Self {
        Self {
            session,
            source: Box::new(source),
        }
    }
}

/// Who a [`HostError::Locked`] message names as the holder: what the lock
/// file recorded, or a generic writer where it recorded nothing.
///
/// The specific name replaces the generic one rather than qualifying it, so
/// the refusal names its cause once. A user told a session is in use is being
/// pointed at a process to go quit, and "another writer (pid 5 of host h)"
/// spends two clauses getting there.
fn holder_name(holder: &Option<LockHolder>) -> String {
    match holder {
        Some(holder) => holder.to_string(),
        None => "another writer".to_string(),
    }
}

/// What a host is built from: the process-wide handles a frontend already
/// assembles at startup.
pub struct HostSetup {
    pub config: Arc<StdMutex<Config>>,
    pub layers: Arc<StdMutex<ConfigLayers>>,
    pub catalog: Arc<Vec<ModelInfo>>,
    /// The process defaults resolved into each session's own run config.
    pub defaults: RunConfigDefaults,
    /// Resume-time settings restoration, `None` on the scripted path.
    pub restore: Option<RestoreContext>,
    pub persistence: ProjectSessions,
    pub auth: AuthStorage,
    /// Default directory for new sessions and project-scoped browsing.
    pub working_directory: PathBuf,
    /// What this host calls itself for a reader, `None` to derive a name
    /// from the working directory.
    ///
    /// A value that is not a legal name ([`aj_wire::normalize_host_name`]) is
    /// dropped in favour of the derivation, so nothing a caller states can put
    /// one on the wire. The `--name` flag refuses first, with a message, which
    /// is what keeps a name a host would not state from costing a startup.
    pub name: Option<String>,
    /// How long an idle, unattached session is held before it is released,
    /// `None` for [`DEFAULT_IDLE_GRACE`].
    pub idle_grace: Option<Duration>,
    /// How many frames one client's live queue holds before an undroppable
    /// frame evicts it, `None` for the fan-out's own default.
    ///
    /// Tuning, not policy: the bound governs live fan-out only, and eviction
    /// and its recovery behave the same at any value.
    pub live_capacity: Option<NonZeroUsize>,
    /// How long the list publisher coalesces background directory changes, `None` for
    /// [`DEFAULT_LIST_COALESCE`].
    ///
    /// Tuning, not policy: frames carry the whole directory, so a shorter tick
    /// only spends more of them on the same answer.
    pub list_coalesce: Option<Duration>,
}

/// The name a host reports when nothing named it: its working directory,
/// abbreviated to `~` under `home`.
///
/// The whole path and not its last segments, because which segments tell two
/// clones apart is not something a host can know about its neighbours.
/// `None` when the path makes no legal name, which leaves the host labelled
/// by its id as an older host's clients already have it.
fn derive_host_name(working_directory: &Path, home: Option<&Path>) -> Option<String> {
    let displayed = aj_conf::display_path_with_home(working_directory, home);
    normalize_host_name(keep_tail(&displayed)).ok().flatten()
}

/// `path` cut to [`MAX_HOST_NAME_BYTES`] from the end.
///
/// A path is told from another by its tail, so an over-long one loses its
/// head. Whole segments where one fits, so what is left reads as a path
/// rather than as a severed first segment, and the severed segment is dropped
/// only when dropping it leaves something to name.
fn keep_tail(path: &str) -> &str {
    if path.len() <= MAX_HOST_NAME_BYTES {
        return path;
    }
    let mut start = path.len() - MAX_HOST_NAME_BYTES;
    // Terminates: the length itself is a boundary.
    while !path.is_char_boundary(start) {
        start += 1;
    }
    if path.as_bytes()[start - 1] == b'/' {
        // The window already begins a segment, so there is nothing severed to
        // drop. `start` is at least one, because the cap is not zero.
        return &path[start..];
    }
    match path[start..].find('/') {
        Some(offset) if start + offset + 1 < path.len() => &path[start + offset + 1..],
        _ => &path[start..],
    }
}

/// An operation on one session.
///
/// Commands that act on "the viewed agent" locally carry the target
/// explicitly, so a client resolves its own view to a parameter.
pub enum Command {
    /// Read or change the goal on the selected user thread.
    Goal(aj_agent::goal::GoalRequest),
    /// Send a prompt. It is saved as the agent's pending input before the
    /// command is answered. An idle agent is then woken to take it, and
    /// behind a running turn it waits as a follow-up.
    Prompt {
        agent: AgentId,
        content: Vec<UserContent>,
    },
    /// Queue steering, or promote the pending follow-up when `text` is
    /// empty.
    Steer {
        agent: AgentId,
        text: String,
    },
    Cancel {
        agent: AgentId,
    },
    /// End a sub-agent assignment, rather than interrupting its current turn.
    KillAgent {
        agent: AgentId,
    },
    Queue(QueueOp),
    Compact {
        instructions: Option<String>,
    },
    Settings(SettingsChange),
    /// Change this session's choice for one provider. None follows its shared
    /// default, and an empty string pins the unnamed credential.
    Account {
        provider: String,
        account: Option<String>,
    },
    /// Edit the selected thread overlay. None removes a key, Some("") sets it empty.
    /// Refused while any work is live.
    Env {
        key: String,
        value: Option<String>,
    },
    /// Name the addressed thread, or the original Main for internal
    /// session creation and captured drafts. `None` clears the label.
    /// The host normalizes and validates the label before opening a writer.
    Tag {
        tag: Option<String>,
    },
    /// Set or clear the session's archived bit.
    ///
    /// Display metadata and nothing else: it touches nothing about the
    /// session's life, so a session working through a turn takes it without
    /// interruption. Explicit in both directions, `false` unarchives, and
    /// nothing else ever clears it.
    Archive {
        archived: bool,
    },
    KillTask {
        task: TaskId,
    },
    /// Resume the main agent's interrupted turn without a new message.
    /// Refused while it is busy or when its last turn finished.
    Continue,
}

/// A withdrawal of one agent's pending message, or a clear of the whole
/// session's queues.
///
/// The queues hold at most one message per agent (the "one message, one
/// kind" invariant), so a withdrawal names the agent rather than a slot.
/// A clear takes no agent: it is session-wide, and only `remove` targets an
/// agent.
pub enum QueueOp {
    Remove { agent: AgentId },
    Clear,
}

/// Which settings axis a change moves, and to what.
#[derive(Clone)]
pub enum SettingsAxis {
    OracleModel(ModelInfo),
    OracleThinking(Option<ThinkingConfig>),
    OracleVerbosity(Option<aj_conf::ConfigVerbosity>),
    Model(ModelInfo),
    Thinking(Option<ThinkingConfig>),
    ThinkingDisplay(Option<ConfigThinkingDisplay>),
    Speed(Option<Speed>),
    Verbosity(Option<aj_conf::ConfigVerbosity>),
}

/// A settings change: the agent it targets, whether it outlives the
/// session, and the axis it moves.
pub struct SettingsChange {
    pub agent: AgentId,
    pub persist: PersistAction,
    pub axis: SettingsAxis,
}

/// What accepting a command handed back.
#[derive(Debug)]
pub enum CommandOutcome {
    Goal(Option<aj_agent::goal::Goal>),
    /// Accepted, with nothing to return.
    Accepted,
    /// Accepted, and the change stored no entry: it was made on a draft,
    /// or the session does not record it. No client is given an entry to
    /// show it from, so the caller shows this confirmation itself.
    Confirmed(String),
    /// The session changed, but a requested save or log record failed.
    /// The caller must not present this as either a complete success or a refusal.
    Incomplete(String),
    /// The withdrawn queued message, so a client can restore it to its
    /// editor the way the local dequeue gesture does. `None` when nothing
    /// was pending.
    Withdrawn(Option<String>),
}

/// One session to attach, with the cursor the client offers for it.
#[derive(Clone)]
pub struct AttachRequest {
    pub session: String,
    /// Explicit Main-thread identity. None is the legacy initial-session open.
    pub thread: Option<aj_session::ThreadId>,
    /// The position of the last entry the client was given. A cursor from
    /// another epoch, or beyond the session's last position, gets a block
    /// that starts afresh.
    pub cursor: Option<Cursor>,
}

/// Whether a stream carries the host's `list` frames.
///
/// A stream that composes its directory elsewhere, a gateway's spliced
/// upstream, has no use for them, and every frame carries the whole directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListFrames {
    Included,
    /// The stream is never offered a `list` frame.
    Omitted,
}

/// What one attached stream owes one of the sessions it named: the block it
/// asked for, or the refusal it gets instead.
///
/// Resolved before the stream is handed back and written in the order the
/// sessions were named, so a client reads one answer per session and can tell
/// which of them it is waiting for.
enum Serving {
    Block(fanout::Subscription, AttachRequest, Arc<ThreadRuntime>),
    Refusal(Frame),
}

/// Direct handles into one live session, for a client attached in process.
///
/// The local frontend attaches through direct handles and channels rather
/// than through HTTP. This is a **read** surface: the
/// footer reads the run config, a task-output overlay the task registry, and
/// none of that goes through a command. The pending-message box does not
/// appear here, it renders the queue snapshot the fold keeps in
/// [`ChatState::queue`](crate::chat::ChatState::queue), which is one path for
/// a local and a remote frontend alike.
///
/// Mutating through these handles is a convention this type cannot enforce,
/// because the handles it hands out (the log, the run config) are
/// the real ones and carry their own mutators. Breaking the convention is
/// invisible rather than loud: a change that bypasses
/// [`SessionHost::command`] is published to no client, so every other
/// client's view silently goes stale, and the local and the remote path
/// stop being one path.
///
/// The tests do use them to stage state the command surface cannot reach: an
/// idle session's pending input, which no command leaves waiting because a
/// prompt to an idle agent starts the turn that takes it.
///
/// Nothing outside this process can have them, so no protocol rule may come
/// to depend on them.
pub struct LocalHandles {
    pub config: Arc<StdMutex<Config>>,
    pub config_layers: Arc<StdMutex<ConfigLayers>>,
    pub session_id: String,
    pub task_registry: TaskRegistry,
    pub registry: SubAgentRegistry,
    pub log: Arc<TokioMutex<SessionLog>>,
    pub run_config: Arc<StdMutex<RunConfigSnapshot>>,
    pub sub_overrides: Arc<StdMutex<HashMap<usize, SubAgentOverrides>>>,
    pub env: AgentEnv,
    /// The session's journal, for composed lifecycle tests.
    #[cfg(any(test, feature = "test-support"))]
    pub journal: aj_session::Journal,
    /// The main agent, for a test that emits an event on the session's bus.
    #[cfg(any(test, feature = "test-support"))]
    pub agent: aj_agent::SharedAgent,
    /// Legacy in-process restoration diagnostics.
    ///
    /// New frontends render one local summary from
    /// [`crate::client::SessionClient::take_first_attach_settings`]. The host
    /// never publishes these lines, which prevents reconnect duplication.
    pub restore_notices: Vec<String>,
}

/// Configuration shared by threads that use the same project file.
struct ProjectContext {
    // Endpoint changes take effect only after restart, including in secondary projects.
    endpoints: Option<(Option<String>, Option<String>)>,
    pub(crate) config: Arc<StdMutex<Config>>,
    pub(crate) layers: Arc<StdMutex<ConfigLayers>>,
}

/// Everything a session's driver needs that is not the session itself.
///
/// Deliberately free of a back-reference to the session map: a driver task
/// holding one would keep the host alive after every handle to it is gone.
pub(crate) struct HostShared {
    pub(crate) catalog: Arc<Vec<ModelInfo>>,
    pub(crate) auth: AuthStorage,
    pub(crate) restore: Option<RestoreContext>,
    pub(crate) fanout: Arc<Fanout>,
}

/// One coordination point per session, including while its first runtime
/// is opening. Observers see only installed runtimes, never wait on the gate.
#[derive(Default)]
struct Slot {
    gate: Arc<TokioMutex<()>>,
    live: Option<LiveEntry>,
}

#[derive(Default)]
struct Registry(StdMutex<HashMap<String, Slot>>);

impl Registry {
    fn slots(&self) -> std::sync::MutexGuard<'_, HashMap<String, Slot>> {
        self.0.lock().expect("session registry poisoned")
    }

    fn runtimes(&self, id: &str) -> Vec<Arc<ThreadRuntime>> {
        self.slots()
            .get(id)
            .and_then(|slot| slot.live.as_ref())
            .map(LiveEntry::snapshot)
            .unwrap_or_default()
    }
}

/// Held from target resolution through command enqueue, not through its
/// reply. A cancelled wait owns nothing. Once work begins the host can move
/// this reservation into the task responsible for completing it.
struct Reservation {
    registry: Arc<Registry>,
    id: String,
    _gate: tokio::sync::OwnedMutexGuard<()>,
}

impl Reservation {
    fn update<T>(&self, action: impl FnOnce(&mut Option<LiveEntry>) -> T) -> T {
        let mut slots = self.registry.slots();
        action(&mut slots.get_mut(&self.id).expect("reserved slot").live)
    }

    fn resources(&self) -> Option<Arc<SessionResources>> {
        self.update(|entry| entry.as_ref().map(|e| Arc::clone(&e.resources)))
    }

    fn runtime(&self, id: Option<aj_session::ThreadId>) -> Option<Arc<ThreadRuntime>> {
        self.update(|entry| entry.as_ref()?.runtime(id))
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let mut slots = self.registry.slots();
        if slots.get(&self.id).is_some_and(|s| s.live.is_none()) {
            slots.remove(&self.id);
        }
    }
}

impl SessionHost {
    async fn reserve(&self, id: &str) -> Result<Reservation, HostError> {
        loop {
            let gate = {
                let mut slots = self.inner.sessions.slots();
                self.alive()?;
                Arc::clone(&slots.entry(id.to_owned()).or_default().gate)
            };
            let guard = Arc::clone(&gate).lock_owned().await;
            let slots = self.inner.sessions.slots();
            self.alive()?;
            // A failed open or final retirement may have removed the slot
            // while we waited. Never admit a request through a stale gate.
            if slots.get(id).is_some_and(|s| Arc::ptr_eq(&s.gate, &gate)) {
                return Ok(Reservation {
                    registry: Arc::clone(&self.inner.sessions),
                    id: id.into(),
                    _gate: guard,
                });
            }
        }
    }
}

/// One thread runtime and its supervised driver.
struct ThreadEntry {
    session: Arc<ThreadRuntime>,
    /// Joined before removing the runtime. Its supervisor retains the shared
    /// session resources until the driver and its task cleanup have ended.
    driver: JoinHandle<()>,
    /// Aborts the inner driver if the host is dropped without shutdown. The
    /// outer owner is left alive to release its lock.
    abort: AbortHandle,
}

/// Shared resources outlive every thread runtime, including Main.
struct SessionResources {
    journal: aj_session::Journal,
    log: Arc<TokioMutex<SessionLog>>,
    sub_agent_ids: aj_agent::SubAgentIds,
    // Blocking recovery and driver owners retain this same resource owner.
    owner: ProjectSessions,
    _lock: Arc<SessionLock>,
    stopped: CancellationToken,
    failure: std::sync::Once,
}

impl SessionResources {
    /// Every driver can observe a fused writer. Only its first report should
    /// detach clients: later reports could catch an attempt to reopen instead.
    /// The owner holds the advisory lock through this transition.
    fn fail(&self, fanout: &Fanout, terminal: Frame) {
        self.failure.call_once(|| {
            self.journal.close();
            fanout.end_session(terminal);
            self.stopped.cancel();
        });
    }

    fn shutdown(&self) {
        self.journal.close();
        self.stopped.cancel();
    }
}

impl Drop for SessionResources {
    fn drop(&mut self) {
        self.journal.close();
    }
}

/// One session owner with independently retained thread runtimes.
struct LiveEntry {
    resources: Arc<SessionResources>,
    threads: Vec<ThreadEntry>,
}

impl LiveEntry {
    fn snapshot(&self) -> Vec<Arc<ThreadRuntime>> {
        self.runtimes().map(|r| Arc::clone(&r.session)).collect()
    }

    fn runtimes(&self) -> impl Iterator<Item = &ThreadEntry> {
        self.threads.iter()
    }

    fn runtime(&self, id: Option<aj_session::ThreadId>) -> Option<Arc<ThreadRuntime>> {
        self.runtimes()
            .find(|entry| entry.session.thread() == id)
            .map(|entry| Arc::clone(&entry.session))
    }

    fn thread(&self, id: aj_session::ThreadId) -> Option<Arc<ThreadRuntime>> {
        self.runtime(Some(id))
    }

    fn shutdown(&self) {
        self.resources.shutdown();
        for thread in self.runtimes() {
            thread.session.request_shutdown();
        }
    }

    async fn join(mut self) {
        // Commands already in flight must finish before the shared writer is
        // sealed. Mark every runtime draining first, so queued notifications
        // cannot start new turns while the owner awaits these queue fences.
        if !self.resources.journal.is_closed() {
            let mut fences = Vec::new();
            for thread in self.runtimes() {
                thread.session.start_draining();
                let (reply, ready) = oneshot::channel();
                if thread.session.send(Request::Drain {
                    reply,
                    closed: self.resources.stopped.clone(),
                }) {
                    fences.push(ready);
                }
            }
            for ready in fences {
                let _ = ready.await;
            }
        }
        self.shutdown();
        for thread in self.threads.drain(..) {
            let _ = thread.driver.await;
        }
    }
}

impl Drop for LiveEntry {
    fn drop(&mut self) {
        // A cancelled or panicking owner must still seal the writer before
        // its drivers release their references to the advisory lock.
        self.shutdown();
        // An orderly join drains the drivers. An abandoned host must also
        // stop work if the last owner is an outstanding construction task.
        for thread in self.runtimes() {
            crate::drop_background_tasks(&thread.session.core.task_registry);
            thread.abort.abort();
        }
    }
}

/// Close every attachment when the host-owned teardown task ends.
struct ShutdownFinish<'a>(&'a HostInner);

impl Drop for ShutdownFinish<'_> {
    fn drop(&mut self) {
        self.0.shared.fanout.close();
    }
}

#[derive(Default)]
struct ShutdownState {
    started: bool,
    complete: bool,
}

struct HostInner {
    usage_sources: crate::usage::UsageSources,
    shared: Arc<HostShared>,
    launch: Arc<ProjectContext>,
    projects: StdMutex<HashMap<Option<PathBuf>, Arc<ProjectContext>>>,
    persistence: ProjectSessions,
    run_config_defaults: RunConfigDefaults,
    host_id: String,
    working_directory: PathBuf,
    /// What this host calls itself on the wire: `--name`, else the working
    /// directory's abbreviation, else nothing.
    name: Option<String>,
    sessions: Arc<Registry>,
    // A create has no session ID to reserve until the store mints one.
    minting: Arc<tokio::sync::RwLock<()>>,
    /// Wall clock and monotonic clock read at the same moment, for
    /// projecting a task's `Instant` onto wall time (see [`wall_clock`]).
    /// Read once per host rather than per call, so the same task's start
    /// time does not move between two reads of the table.
    clock_anchor: (DateTime<Utc>, Instant),
    /// The store's own sessions as the host last read them. A `list` refresh
    /// runs on a coalescing tick that session events drive, so it must not
    /// read the store. Shared with the blocking task an enumeration runs on.
    cold: Arc<ColdSessions>,
    idle_grace: Duration,
    list_coalesce: Duration,
    /// How many directories the list publisher has composed, see
    /// [`SessionHost::list_builds`].
    list_builds: AtomicU64,
    /// Set by [`SessionHost::shutdown`], and never cleared: a host is torn
    /// down once. Every operation refuses afterwards (see
    /// [`SessionHost::alive`]).
    shut_down: AtomicBool,
    /// One owned teardown task serves every shutdown caller. Cancelling a
    /// caller cannot transfer join ownership or make a later caller report
    /// completion early.
    shutdown: StdMutex<ShutdownState>,
    shutdown_changed: tokio::sync::Notify,
}

/// Owns every live session in this process and serves attachments and
/// commands against them.
#[derive(Clone)]
pub struct SessionHost {
    inner: Arc<HostInner>,
}

impl SessionHost {
    /// Build a host over `setup`'s session store, minting or reading back
    /// the store's stable host id.
    pub fn new(setup: HostSetup) -> Result<Self, HostError> {
        Self::with_usage_sources(setup, crate::usage::UsageSources::default())
    }

    /// Build a host with explicit provider usage and reset adapters.
    pub fn with_usage_sources(
        setup: HostSetup,
        usage_sources: crate::usage::UsageSources,
    ) -> Result<Self, HostError> {
        let HostSetup {
            config,
            layers,
            catalog,
            defaults,
            restore,
            persistence,
            auth,
            working_directory,
            name,
            idle_grace,
            live_capacity,
            list_coalesce,
        } = setup;
        let persistence = persistence.with_working_directory(working_directory.clone());
        let database = persistence.sqlite_path();
        let host_id = resolve_host_id(
            database
                .parent()
                .unwrap_or_else(|| persistence.sessions_dir()),
        )?;
        // A startup fact like the id. Derived per hello instead, it could
        // answer two clients differently when the environment moves under a
        // long-lived process. A stated name is re-checked here because this
        // field is public and what it holds ends up painted on a peer.
        let name = name
            .and_then(|name| normalize_host_name(&name).ok().flatten())
            .or_else(|| derive_host_name(&working_directory, aj_conf::home_dir().as_deref()));
        let inner = Arc::new(HostInner {
            usage_sources,
            projects: Default::default(),
            launch: Arc::new(ProjectContext {
                endpoints: None,
                config,
                layers,
            }),
            shared: Arc::new(HostShared {
                catalog,
                auth,
                restore,
                fanout: Arc::new(Fanout::new(live_capacity)),
            }),
            cold: Arc::new(ColdSessions::new(persistence.clone())),
            persistence,
            run_config_defaults: defaults,
            host_id,
            working_directory,
            name,
            sessions: Arc::default(),
            minting: Arc::default(),
            clock_anchor: (Utc::now(), Instant::now()),
            idle_grace: idle_grace.unwrap_or(DEFAULT_IDLE_GRACE),
            list_coalesce: list_coalesce.unwrap_or(DEFAULT_LIST_COALESCE),
            list_builds: AtomicU64::new(0),
            shut_down: AtomicBool::new(false),
            shutdown: StdMutex::new(ShutdownState::default()),
            shutdown_changed: tokio::sync::Notify::new(),
        });
        // Host startup is an enumeration point, one of the few places the
        // cold cache is rebuilt from the store. Nothing is live yet, and a
        // store that cannot be read is not fatal: the next enumeration point
        // tries again.
        //
        // Populate the directory from SQLite without opening any conversations.
        if let Err(err) = inner.cold.enumerate() {
            tracing::warn!("could not read the session store at startup: {err}");
        }
        spawn_list_publisher(&inner);
        spawn_idle_sweeper(&inner);
        Ok(Self { inner })
    }

    /// Select a project by the directory the agent will actually use. No
    /// request changes the process directory or replaces another driver's view.
    async fn project_context(
        &self,
        session: &str,
        thread: Option<aj_session::ThreadId>,
    ) -> Result<(Arc<ProjectContext>, PathBuf), HostError> {
        let host = self.clone();
        let session = session.to_string();
        tokio::task::spawn_blocking(move || host.load_context(&session, thread))
            .await
            .map_err(internal)?
    }

    fn load_context(
        &self,
        session: &str,
        thread: Option<aj_session::ThreadId>,
    ) -> Result<(Arc<ProjectContext>, PathBuf), HostError> {
        let store = self.store_for(session)?;
        let foreign = store.project_id() != self.inner.persistence.project_id();
        let target = match thread {
            Some(thread) => Some(thread),
            None => store
                .user_threads(session)
                .map_err(internal)?
                .and_then(|ids| ids.into_iter().next()),
        };
        let recorded = match target {
            Some(thread) => store.thread_directory(session, thread).map_err(internal)?,
            None => None,
        };
        let cwd = match recorded {
            Some(path) => path,
            None if foreign => {
                return Err(HostError::Conflict {
                    reason: format!(
                        "Resume this legacy thread in project {} first to record its working directory.",
                        store.project_id()
                    ),
                });
            }
            None => self.inner.working_directory.clone(),
        };
        let base = &self.inner.launch;
        if !foreign && cwd == self.inner.working_directory {
            return Ok((Arc::clone(base), cwd));
        }
        if !cwd.is_dir() {
            return Err(HostError::Conflict {
                reason: format!("working directory unavailable: {}", cwd.display()),
            });
        }
        let path = Config::project_config_file_path_in(&cwd);
        if !foreign
            && path
                == base
                    .layers
                    .lock()
                    .expect("config layers mutex poisoned")
                    .project_path
        {
            return Ok((Arc::clone(base), cwd));
        }
        let cached = self
            .inner
            .projects
            .lock()
            .expect("projects mutex poisoned")
            .get(&path)
            .cloned();
        if let Some(project) = cached {
            return Ok((project, cwd));
        }
        let (project, diagnostics) = Config::load_project_in(&cwd);
        for diagnostic in diagnostics {
            tracing::warn!(?diagnostic, "project configuration");
        }
        let mut projects = self.inner.projects.lock().expect("projects mutex poisoned");
        let project = projects.entry(path.clone()).or_insert_with(|| {
            let (layers, config) =
                ConfigLayers::for_project(&base.layers, &base.config, project, path);
            let endpoints = {
                let snapshot = config.lock().expect("config mutex poisoned");
                Some((
                    snapshot.model_url.clone(),
                    snapshot.oracle_model_url.clone(),
                ))
            };
            Arc::new(ProjectContext {
                endpoints,
                config,
                layers,
            })
        });
        Ok((Arc::clone(project), cwd))
    }

    // A settings read must not start a runtime. Resolve a missing ID only
    // for a draft or an unambiguous session, never by picking a sibling.
    async fn settings_context(
        &self,
        session: &str,
        thread: Option<aj_session::ThreadId>,
    ) -> Result<(Arc<ProjectContext>, PathBuf), HostError> {
        self.alive()?;
        validate_session_id(session)?;
        let runtimes = self.inner.sessions.runtimes(session);
        let host = self.clone();
        let id = session.to_owned();
        tokio::task::spawn_blocking(move || {
            let target =
                host.validate_target(&id, thread, !runtimes.is_empty(), thread.is_none())?;
            if let Some(live) = runtimes.iter().find(|r| r.thread() == target) {
                return Ok((
                    Arc::clone(&live.project),
                    live.core.env.working_directory.clone(),
                ));
            }
            host.load_context(&id, target)
        })
        .await
        .map_err(internal)?
    }

    /// Model choices with configured host credentials, without validating or
    /// refreshing them. Reads current auth state without config or skill discovery.
    /// The session supplies routing only and is not materialized.
    pub async fn models(&self, session: &str) -> Result<Vec<ModelInfo>, HostError> {
        let _ = self.live_or_cold(session).await?;
        self.authenticated_models().await
    }

    async fn authenticated_models(&self) -> Result<Vec<ModelInfo>, HostError> {
        let shared = &self.inner.shared;
        let mut providers = BTreeMap::new();
        let mut models = Vec::new();
        for model in shared.catalog.iter() {
            if let Some(custom) = &model.custom_auth {
                if crate::model::custom_api_key(custom).is_ok() {
                    models.push(model.clone());
                }
                continue;
            }
            let available = match providers.get(&model.provider) {
                Some(available) => *available,
                None => {
                    let available = shared
                        .auth
                        .has_auth(&model.provider)
                        .await
                        .map_err(|err| HostError::Internal(Box::new(err)))?;
                    providers.insert(model.provider.clone(), available);
                    available
                }
            };
            if available {
                models.push(model.clone());
            }
        }
        Ok(models)
    }

    /// Resolve editor settings against the addressed project's layer without
    /// opening a runtime.
    pub async fn config(
        &self,
        session: &str,
        thread: Option<aj_session::ThreadId>,
    ) -> Result<aj_wire::HostConfig, HostError> {
        let (project, cwd) = self.settings_context(session, thread).await?;
        let skills = Self::discover_skills(&project, cwd)
            .await?
            .into_iter()
            .map(|skill| skill.name)
            .collect();
        let models = self.authenticated_models().await?;
        let layers = project.layers.lock().expect("config layers mutex poisoned");
        Ok(aj_wire::HostConfig {
            user: crate::settings::host_values(&layers.user),
            effective: crate::settings::host_values(&layers.effective()),
            project_keys: layers
                .project
                .set_keys()
                .filter(|key| !crate::settings::is_presentation(key))
                .map(String::from)
                .collect(),
            has_project: layers.project_path.is_some(),
            models,
            tools: aj_tools::get_builtin_tools(&aj_tools::BuiltinToolOptions::default())
                .into_iter()
                .map(|tool| tool.name)
                .collect(),
            skills,
        })
    }

    /// Write one user setting or a setting in the addressed project.
    pub async fn edit_config(
        &self,
        session: &str,
        thread: Option<aj_session::ThreadId>,
        edit: aj_wire::ConfigEdit,
    ) -> Result<(), HostError> {
        let catalog = Arc::clone(&self.inner.shared.catalog);
        let (project, _) = self.settings_context(session, thread).await?;
        tokio::task::spawn_blocking(move || {
            crate::settings::edit_config(&project.layers, &project.config, &catalog, edit)
        })
        .await
        .map_err(|err| HostError::Internal(err.into()))?
    }

    /// Discover in the addressed directory using the user's disabled-skills defaults.
    /// A running session keeps the skill listing frozen in its environment.
    pub async fn skills(
        &self,
        session: &str,
        thread: Option<aj_session::ThreadId>,
    ) -> Result<Vec<aj_wire::SkillInfo>, HostError> {
        let (project, cwd) = self.settings_context(session, thread).await?;
        Self::discover_skills(&project, cwd).await
    }

    async fn discover_skills(
        project: &ProjectContext,
        cwd: PathBuf,
    ) -> Result<Vec<aj_wire::SkillInfo>, HostError> {
        let disabled = project
            .layers
            .lock()
            .expect("config layers mutex poisoned")
            .user
            .disabled_skills
            .clone();
        tokio::task::spawn_blocking(move || {
            aj_conf::skills::discover_skills_in(&cwd, &disabled)
                .0
                .into_iter()
                .map(|skill| aj_wire::SkillInfo {
                    name: skill.name,
                    description: skill.description,
                    path: skill.path.display().to_string(),
                    enabled: skill.enabled,
                    disable_model_invocation: skill.disable_model_invocation,
                })
                .collect()
        })
        .await
        .map_err(|err| HostError::Internal(err.into()))
    }

    pub async fn toggle_skill(
        &self,
        session: &str,
        thread: Option<aj_session::ThreadId>,
        toggle: aj_wire::SkillToggle,
    ) -> Result<(), HostError> {
        let (project, cwd) = self.settings_context(session, thread).await?;
        if !Self::discover_skills(&project, cwd)
            .await?
            .iter()
            .any(|skill| skill.name == toggle.name)
        {
            return Err(HostError::Invalid(format!(
                "Unknown skill {:?}.",
                toggle.name
            )));
        }
        let note = tokio::task::spawn_blocking(move || {
            crate::settings::persist_user(&project.layers, &project.config, |config| {
                if toggle.disable {
                    if !config.disabled_skills.contains(&toggle.name) {
                        config.disabled_skills.push(toggle.name.clone());
                    }
                } else {
                    config.disabled_skills.retain(|name| name != &toggle.name);
                }
            })
        })
        .await
        .map_err(|err| HostError::Internal(err.into()))?;
        match note {
            Some(note) => Err(HostError::Internal(note.into())),
            None => Ok(()),
        }
    }

    /// Protocol identity, the reachability and identity probe.
    pub fn hello(&self) -> Hello {
        Hello {
            protocol: PROTOCOL_VERSION,
            app_version: crate::VERSION.to_string(),
            host_id: self.inner.host_id.clone(),
            working_directory: Some(self.inner.working_directory.clone()),
            name: self.inner.name.clone(),
        }
    }

    /// Create a session in the host's working directory and hold it live.
    pub async fn create(&self) -> Result<String, HostError> {
        self.alive()?;
        self.mint(None, None, None).await
    }

    /// Whether a create naming `host` is this host's to serve.
    ///
    /// A host serves exactly one working directory, so the only session it can
    /// create is its own: an absent name and this host's own id are the same
    /// request, and any other id is a create for a store this process does not
    /// hold. [`HostError::Unsupported`], so a 409 rather than a 400: nothing
    /// about the request is malformed, and the very same one against the host
    /// it names may well succeed.
    pub fn creates_here(&self, host: Option<&str>) -> Result<(), HostError> {
        let own = &self.inner.host_id;
        match host {
            None => Ok(()),
            Some(named) if named == own => Ok(()),
            Some(named) => Err(HostError::Unsupported(format!(
                "this host is {own}, not {named:?}: a host creates sessions only in its own \
                 working directory"
            ))),
        }
    }

    /// Creates a session with creator-selected settings, a first prompt, a tag,
    /// and an initial environment map.
    ///
    /// Creation is the operation that either happens or does not. Every
    /// setting, the prompt, tag, and environment are validated before a
    /// log is created, so a request this host refuses
    /// ([`CreateError::Refused`]) leaves no discoverable empty session behind.
    ///
    /// The tag is part of the mint: it waits in the session's draft and is
    /// stored with its first input. The prompt is applied once the session
    /// is live, through the command a later prompt takes. A prompt the
    /// session refuses is not a failed create: the answer is a
    /// [`PartialCreate`] naming the session, which is live and in the
    /// directory ("session <id> created, first prompt not applied:
    /// <reason>"), so the caller prompts again rather than creating a second
    /// session. A minted session is never deleted to make an error tidier.
    pub async fn create_with(
        &self,
        settings: Option<SessionSettings>,
        prompt: Option<Vec<UserContent>>,
        tag: Option<String>,
        session_env: Option<BTreeMap<String, String>>,
    ) -> Result<String, CreateError> {
        self.alive()?;
        if let Some(content) = prompt.as_deref() {
            validate_prompt(content)?;
        }
        let tag = normalize_tag(tag.as_deref().unwrap_or_default())
            .map_err(|err| HostError::Invalid(format!("tag: {err}")))?;
        if let Some(env) = session_env.as_ref() {
            validate_session_env(env)
                .map_err(|err| HostError::Invalid(format!("session env: {err}")))?;
        }
        let session = self.mint(settings.as_ref(), session_env, tag).await?;
        if let Some(content) = prompt {
            let prompt = Command::Prompt {
                agent: AgentId::Main,
                content,
            };
            if let Err(err) = self.command(&session, prompt).await {
                return Err(PartialCreate::prompt(session, err).into());
            }
        }
        Ok(session)
    }

    /// Mint a session with `settings` resolved against this host's catalog
    /// and hold it live, answering its id.
    ///
    /// The half of a create that is all-or-nothing. Callers gate on
    /// [`Self::alive`] first, so that a shut-down host refuses before it
    /// validates anything.
    async fn mint(
        &self,
        settings: Option<&SessionSettings>,
        session_env: Option<BTreeMap<String, String>>,
        tag: Option<String>,
    ) -> Result<String, HostError> {
        let mint = Arc::clone(&self.inner.minting).read_owned().await;
        self.alive()?;
        let create = (settings.cloned(), session_env, tag);
        let host = self.clone();
        let live = tokio::spawn(async move {
            let _mint = mint;
            host.alive()?;
            host.materialize(None, None, create).await
        })
        .await
        .map_err(internal)??;
        Ok(live.id().to_string())
    }

    /// Resolves a wire model-selection triple against this host's catalog.
    ///
    /// The returned row is host-owned data with an optional client URL
    /// override. Callers pass it to [`SettingsAxis::Model`] rather than
    /// accepting a catalog object from the wire.
    pub fn resolve_model_selection(
        &self,
        selection: &ModelSelection,
    ) -> Result<ModelInfo, HostError> {
        resolve_model_selection(
            &self.inner.shared.catalog,
            &self.inner.run_config_defaults.startup().main,
            selection,
        )
    }

    /// Open a stream and serve an attach block for every session it can
    /// resolve, and a session-scoped refusal for every session it cannot.
    ///
    /// Registering the subscriber and reading a session's block are atomic
    /// with respect to that session's commits: an entry committed in between
    /// is either in the block, and its frame is filtered against the block's
    /// last position, or after it, and its frame is delivered. So a client
    /// can neither miss an entry nor be sent one twice. That is what makes
    /// attaching a single round trip with no client-side buffer-and-reconcile
    /// dance.
    ///
    /// A stream never fails wholesale over one bad session. Each
    /// named session gets one of two answers, in the order it was named: its
    /// attach block, or an `error` frame carrying why this host could not
    /// serve it (an id its store could never hold, one it does not have, one
    /// another writer holds). Refusing the request instead would cost the
    /// client every healthy session it named. What does fail the request is
    /// what is wrong with the request rather than with a session: a session
    /// named twice, and a host that is shut down.
    pub async fn attach(&self, requests: &[AttachRequest]) -> Result<Attachment, HostError> {
        self.attach_with(requests, ListFrames::Included).await
    }

    /// [`Self::attach`], choosing whether the stream carries `list` frames.
    pub async fn attach_with(
        &self,
        requests: &[AttachRequest],
        list: ListFrames,
    ) -> Result<Attachment, HostError> {
        self.alive()?;
        // One block per named session is the client contract, and
        // a duplicate would be served two: the second would open a block
        // the client is not expecting and quiesce state it just applied. It
        // is the request that is malformed, not a session, so it is refused
        // as one.
        let mut names = Vec::with_capacity(requests.len());
        for request in requests {
            let target = (request.session.clone(), request.thread);
            if names.contains(&target) {
                return Err(HostError::Invalid(
                    "a thread is named twice in one attach".into(),
                ));
            }
            names.push(target);
        }
        let (id, subscriptions, live_frames, cancelled) =
            self.inner.shared.fanout.register_targets(&names, list);
        let stopped = live_frames.block_stop_token();
        // Own registration before the first await: cancellation or a failed
        // open drops the attachment and releases all pending interest.
        let (attachment, block_tx, block_complete) = Attachment::new(
            id,
            live_frames,
            cancelled.clone(),
            Arc::clone(&self.inner.shared.fanout),
        );
        // Resolved up front, so that returning means every block this stream
        // owes can be written.
        let mut serving = Vec::with_capacity(requests.len());
        for (request, subscription) in requests.iter().zip(subscriptions) {
            let live = match request.thread {
                Some(thread) => self
                    .live_branch_locked(&aj_wire::ThreadAddress {
                        session: request.session.clone(),
                        thread,
                    })
                    .await
                    .map(|(_, live)| live),
                None => self.live(&request.session).await,
            };
            match live {
                Ok(session) => {
                    let epoch = session.status().epoch.clone();
                    if self
                        .inner
                        .shared
                        .fanout
                        .bind_runtime(subscription, &epoch, session.thread())
                        != fanout::BindOutcome::Bound
                    {
                        continue;
                    }
                    // An open that repaired an interrupted final write, or
                    // could not restore a sub-agent, owes its opening client
                    // an ephemeral notice. Published after the block is
                    // bound, so the attaching subscriber retains it as a
                    // reliable transient and releases it after its CaughtUp;
                    // taken once, so later attaches to this materialization
                    // stay ordinary.
                    for text in session.core.take_open_notices() {
                        let epoch = session.status().epoch.clone();
                        self.inner.shared.fanout.publish(Frame::Event {
                            thread: session.thread(),
                            session: request.session.clone(),
                            epoch,
                            event: AgentEvent::Notice {
                                agent_id: AgentId::Main,
                                text,
                            }
                            .into(),
                        });
                    }
                    serving.push(Serving::Block(subscription, request.clone(), session));
                }
                Err(err) => {
                    // Off the attach set again: this host may hold the session
                    // later, for somebody else, and its frames must not reach a
                    // stream that was never served its block.
                    self.inner.shared.fanout.detach(subscription);
                    serving.push(Serving::Refusal(Frame::Error {
                        thread: request.thread,
                        session: request.session.clone(),
                        code: err.code().to_string(),
                        message: err.to_string(),
                    }));
                }
            }
        }
        if list == ListFrames::Included {
            // A stream that takes `list` frames is an enumeration point, so
            // its first directory shows what the store holds now. Placed
            // after the materializations, whose sessions are then live and
            // need no row. A store that cannot be read does not fail an
            // attach whose sessions all resolved. A stream without `list`
            // frames shows no directory, and reads none.
            if let Err(err) = self.enumerate().await {
                tracing::warn!("could not re-read the session store for an attach: {err}");
            }
            let sessions = self.directory().sessions;
            // Teardown can drain the live map while the directory is being
            // composed. Its cold rows must not replace clients' live positions.
            self.alive()?;
            self.inner.shared.fanout.publish_initial_list(id, sessions);
        }
        // Registered above before any block is read: from here on every
        // frame this host publishes is either queued behind the block or filtered
        // against its boundary, which is the atomicity the doc promises.
        let host = self.clone();
        tokio::spawn(async move {
            let mut completed = true;
            for item in serving {
                let served = match item {
                    Serving::Block(subscription, request, session) => {
                        host.serve_block(subscription, &request, &session, &block_tx, &stopped)
                            .await
                    }
                    Serving::Refusal(frame) => send_block_frame(&block_tx, &stopped, frame).await,
                };
                if !served {
                    completed = false;
                    break;
                }
            }
            if completed {
                block_complete.finish();
            }
        });
        Ok(attachment)
    }

    /// Apply a command to `session`, materializing it if it is only on disk.
    ///
    /// The session reservation is held from materialization through the send, which
    /// is what keeps a release from landing in between: a
    /// command either reaches the driver ahead of the release request, and the
    /// driver then declines to go, or it waits out the whole teardown and
    /// re-materializes. The reply is awaited with the reservation released, since
    /// requests are answered in arrival order and this one is already queued.
    pub async fn command(
        &self,
        session: &str,
        command: Command,
    ) -> Result<CommandOutcome, HostError> {
        if matches!(command, Command::Tag { .. } | Command::Archive { .. }) {
            return self.metadata(session, None, command).await;
        }
        let (reply, outcome) = oneshot::channel();
        {
            let (_sessions, live) = self.open_locked(session, None, true).await?;
            if !live.send(Request::Command { command, reply }) {
                return Err(HostError::Internal("session driver is gone".into()));
            }
        }
        outcome
            .await
            .map_err(|_| HostError::Internal("session driver dropped the request".into()))?
    }

    /// Apply an operation to an explicitly named Main thread. Labels and
    /// archive markers belong to that thread, not its session group.
    pub async fn thread_command(
        &self,
        address: &aj_wire::ThreadAddress,
        command: Command,
    ) -> Result<CommandOutcome, HostError> {
        if matches!(command, Command::Tag { .. } | Command::Archive { .. }) {
            return self
                .metadata(&address.session, Some(address.thread), command)
                .await;
        }
        let (reply, outcome) = oneshot::channel();
        {
            let (_sessions, live) = self.live_branch_locked(address).await?;
            if !live.send(Request::Command { command, reply }) {
                return Err(HostError::Internal("thread driver is gone".into()));
            }
        }
        outcome
            .await
            .map_err(|_| HostError::Internal("thread driver dropped the request".into()))?
    }

    /// Preview permanent deletion, or commit exactly the supplied preview.
    /// A session has one writer and one ancestry cache. All of its runtimes
    /// must be idle and reopen from the store after a successful deletion.
    pub async fn delete(
        &self,
        session: &str,
        thread: Option<aj_session::ThreadId>,
        confirm: Option<&aj_wire::Deletion>,
    ) -> Result<aj_wire::Deletion, HostError> {
        validate_session_id(session)?;
        let permit = self.reserve(session).await?;
        let resources = permit.resources();
        if self
            .validate_target(session, thread, resources.is_some(), false)?
            .is_none()
        {
            return Err(HostError::Conflict {
                reason: "Only stored sessions can be deleted.".into(),
            });
        }
        let (store, lock) = match &resources {
            Some(owner) => (owner.owner.clone(), Arc::clone(&owner._lock)),
            None => self.claim(session)?,
        };
        // Reservation excludes new commands, not ones already queued.
        // Fence the drivers after those commands. Dropping the decisions
        // (preview, failure, cancellation) lets each driver continue.
        let mut decisions = Vec::new();
        for runtime in self.inner.sessions.runtimes(session) {
            let (reply, ready) = oneshot::channel();
            runtime.send(Request::FenceDeletion { reply });
            decisions.push(ready.await.map_err(internal)??);
        }
        let confirm = confirm.map(|plan| aj_session::Deletion {
            session_deleted: plan.session_deleted,
            threads: plan.threads,
            entries: plan.entries,
            agents: plan.agents,
            revision: plan.revision.clone(),
        });
        let host = self.clone();
        // A disconnected client must not abandon the reservation or wake
        // stale runtimes while SQLite is committing in a blocking task.
        tokio::spawn(async move {
            let _lock = lock;
            let session = permit.id.clone();
            let commit = confirm.is_some();
            let plan = tokio::task::spawn_blocking(move || {
                let _log = resources.as_ref().map(|owner| owner.log.blocking_lock());
                let plan = store.delete(&session, thread, confirm.as_ref())?;
                if commit && let Some(owner) = &resources {
                    owner.journal.close();
                }
                Ok::<_, aj_session::SessionError>(plan)
            })
            .await
            .map_err(internal)?
            .map_err(|error| match error {
                aj_session::SessionError::DeletionConflict(reason) => {
                    HostError::Conflict { reason }
                }
                other => internal(other),
            })?;
            if commit {
                for decision in decisions {
                    let _ = decision.send(());
                }
                if let Some(entry) = permit.update(Option::take) {
                    entry.join().await;
                }
                let session = permit.id.clone();
                host.inner
                    .shared
                    .fanout
                    .end_session(if plan.session_deleted {
                        Frame::Error {
                            session,
                            thread: None,
                            code: "unknown_session".into(),
                            message: "This session was deleted.".into(),
                        }
                    } else {
                        Frame::Reset {
                            session,
                            thread: None,
                        }
                    });
                if let Err(error) = host.enumerate().await {
                    tracing::warn!("could not refresh the directory after deletion: {error}");
                }
                host.inner.shared.fanout.request_list_publish();
            }
            Ok(aj_wire::Deletion {
                session_deleted: plan.session_deleted,
                threads: plan.threads,
                entries: plan.entries,
                agents: plan.agents,
                revision: plan.revision,
            })
        })
        .await
        .map_err(internal)?
    }

    async fn metadata(
        &self,
        session: &str,
        thread: Option<aj_session::ThreadId>,
        command: Command,
    ) -> Result<CommandOutcome, HostError> {
        self.alive()?;
        let command = match command {
            Command::Tag { tag } => Command::Tag {
                tag: normalize_tag(tag.as_deref().unwrap_or_default())
                    .map_err(|error| HostError::Invalid(error.to_string()))?,
            },
            command => command,
        };
        validate_session_id(session)?;
        let permit = self.reserve(session).await?;
        let resources = permit.resources();
        let target = self.validate_target(session, thread, resources.is_some(), false)?;
        if let Some(owner) = resources {
            // Metadata uses the shared writer, not a branch binding: binding
            // an unopened sibling can settle its interrupted turn. The same
            // log lock also makes the draft check atomic with its first commit.
            let mut log = owner.log.lock().await;
            if thread.is_none() && matches!(command, Command::Tag { .. }) && log.is_durable() {
                return Err(HostError::Conflict {
                    reason: "the draft is already stored; address its thread explicitly".into(),
                });
            }
            match &command {
                Command::Tag { tag } => match target {
                    Some(target) => log.set_branch_tag(target, tag.as_deref()),
                    None => log.set_tag(tag.as_deref()),
                },
                Command::Archive { archived } if thread.is_none() => log.set_archived(*archived),
                Command::Archive { archived } => {
                    log.set_branch_archived(target.expect("validated thread"), *archived)
                }
                _ => unreachable!(),
            }
            .map_err(internal)?;
            drop(log);
            if thread.is_none() {
                for runtime in self.inner.sessions.runtimes(session) {
                    let mut status = runtime.status();
                    match &command {
                        Command::Tag { tag } => status.tag = tag.clone(),
                        Command::Archive { archived } => status.archived = *archived,
                        _ => unreachable!(),
                    }
                }
            }
        } else {
            if thread.is_none() && matches!(command, Command::Tag { .. }) {
                return Err(HostError::Conflict { reason: "there is no live draft to name; open the draft or address its stored thread explicitly".into() });
            }
            let (store, lock) = self.claim(session)?;
            let session = session.to_owned();
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                let _lock = lock;
                match command {
                    Command::Tag { tag } => store.write_branch_tag(
                        &session,
                        target.expect("validated thread"),
                        tag.as_deref(),
                    ),
                    Command::Archive { archived } if thread.is_none() => {
                        store.write_archived(&session, archived)
                    }
                    Command::Archive { archived } => store.write_branch_archived(
                        &session,
                        target.expect("validated thread"),
                        archived,
                    ),
                    _ => unreachable!(),
                }
                .map_err(internal)
            })
            .await
            .map_err(internal)??;
        }
        self.enumerate().await?;
        self.inner.shared.fanout.request_list_publish();
        Ok(CommandOutcome::Accepted)
    }

    /// Create a distinct thread with its first durable action. Source work
    /// remains bound to its original thread throughout preparation and commit.
    pub async fn fork(
        &self,
        source: &aj_wire::ThreadAddress,
        request: aj_wire::ForkRequest,
    ) -> Result<aj_wire::ThreadCreated, HostError> {
        use aj_agent::queue::{PendingInput, PendingKind, Waiting};
        use aj_wire::ForkStart;
        let (permit, original) = self.live_branch_locked(source).await?;
        let journal = original.core.journal.clone();
        let (at, read) = {
            let log = original.core.log.lock().await;
            let at = head::resolve_target(&log, &request.at)?;
            let read = log
                .branch_read_at(&at)
                .map_err(internal)?
                .ok_or_else(|| HostError::Invalid("a fork needs a committed entry".into()))?;
            (at, read)
        };
        let snapshot = tokio::task::spawn_blocking(move || read.read())
            .await
            .map_err(internal)?
            .map_err(internal)?;
        let settings = snapshot
            .agent_branch(AgentId::Main)
            .map(|thread| thread.settings())
            .unwrap_or_default();
        let run = original
            .core
            .run_config
            .lock()
            .expect("run config mutex poisoned")
            .clone();
        let prepared = head::prepare(run, &settings, &self.inner.shared, &request.changes).await?;
        let mut entries = head::entries(&request.changes, &prepared);
        let mut goal_to_resume = None;
        let input = match request.start {
            ForkStart::Prompt { input } => {
                let content = input.into_content();
                validate_prompt(&content)?;
                Some(Waiting::Input(
                    PendingKind::FollowUp,
                    PendingInput::new(content),
                ))
            }
            ForkStart::Goal {
                objective,
                token_budget,
            } => {
                let objective = driver::goal::validate_objective(objective)
                    .map_err(driver::goal::host_error)?;
                if token_budget == Some(0) {
                    return Err(HostError::Invalid("token budget must be positive".into()));
                }
                let id = mint_epoch();
                entries.push(aj_session::LogEntryKind::GoalChange {
                    goal: Some(aj_session::GoalRecord {
                        id: id.clone(),
                        objective,
                        token_budget,
                        status: aj_agent::goal::GoalStatus::Paused,
                    }),
                });
                goal_to_resume = Some(id);
                None
            }
        };
        let fork = journal
            .fork_branch(&at, entries, input)
            .await
            .map_err(internal)?;
        let address = aj_wire::ThreadAddress {
            session: source.session.clone(),
            thread: fork.id().expect("fork commits its thread"),
        };
        // The thread and its first action exist from here on. Startup can
        // fail, but a caller must retain this address rather than fork again.
        // A disconnect after acceptance must not strand the first action.
        let host = self.clone();
        let target = address.clone();
        let startup = tokio::spawn(async move {
            host.enumerate().await?;
            let live = host
                .materialize_branch(&permit, &target, Some(prepared))
                .await?;
            let (reply, outcome) = oneshot::channel();
            let request = match goal_to_resume {
                Some(id) => Request::Command {
                    command: Command::Goal(aj_agent::goal::GoalRequest::for_goal(
                        id,
                        aj_agent::goal::GoalAction::Resume,
                    )),
                    reply,
                },
                None => Request::Wake { reply },
            };
            if !live.send(request) {
                return Err(HostError::Internal("thread driver is gone".into()));
            }
            drop(permit);
            outcome.await.map_err(|_| {
                HostError::Internal("thread driver dropped its first action".into())
            })??;
            Ok(())
        })
        .await
        .unwrap_or_else(|err| Err(internal(err)));
        self.inner.shared.fanout.request_list_publish();
        Ok(aj_wire::ThreadCreated {
            address,
            incomplete: startup.err().map(|error| error.to_string()),
        })
    }

    pub async fn thread_history(
        &self,
        address: &aj_wire::ThreadAddress,
        agent: AgentId,
        before: u64,
        limit: u64,
    ) -> Result<aj_wire::HistoryPage, HostError> {
        let (page, epoch) = self
            .read_branch(address, move |read| {
                read.for_client()
                    .page(agent, before, limit.min(MAX_HISTORY_PAGE))
            })
            .await?;
        Ok(aj_wire::HistoryPage {
            epoch,
            page: page.sent(),
        })
    }

    async fn read_branch<T: Send + 'static>(
        &self,
        address: &aj_wire::ThreadAddress,
        answer: impl FnOnce(ThreadRead) -> Result<T, aj_session::SessionError> + Send + 'static,
    ) -> Result<(T, String), HostError> {
        self.alive()?;
        validate_session_id(&address.session)?;
        self.open_target(&address.session, Some(address.thread))
            .await?;
        let live = self
            .inner
            .sessions
            .slots()
            .get(&address.session)
            .and_then(|slot| slot.live.as_ref()?.thread(address.thread));
        let planned = match live {
            Some(live) => {
                let log = live.core.journal.lock().await;
                Some((log.branch_read(AgentId::Main), live.status().epoch.clone()))
            }
            None => None,
        };
        let persistence = self.store_for(&address.session)?;
        let address = address.clone();
        tokio::task::spawn_blocking(move || {
            let (read, epoch) = match planned {
                Some(planned) => planned,
                None => (
                    ThreadRead::of_stored_branch(&persistence, &address.session, address.thread)
                        .map_err(internal)?,
                    String::new(),
                ),
            };
            let value = answer(read).map_err(internal)?;
            Ok((value, epoch))
        })
        .await
        .map_err(internal)?
    }

    pub async fn thread_environment(
        &self,
        address: &aj_wire::ThreadAddress,
    ) -> Result<BTreeMap<String, String>, HostError> {
        let (env, _) = self
            .read_branch(address, |read| {
                Ok(read
                    .state_only()
                    .read()?
                    .session_env()
                    .cloned()
                    .unwrap_or_default())
            })
            .await?;
        Ok(env)
    }

    pub async fn thread_accounts(
        &self,
        address: &aj_wire::ThreadAddress,
        provider: Option<&str>,
    ) -> Result<aj_wire::AccountList, HostError> {
        self.open_target(&address.session, Some(address.thread))
            .await?;
        let live = self
            .inner
            .sessions
            .slots()
            .get(&address.session)
            .and_then(|slot| slot.live.as_ref()?.thread(address.thread));
        let run = match live {
            Some(live) => Arc::clone(&live.core.run_config),
            None => {
                let (settings, _) = self
                    .read_branch(address, |read| {
                        Ok(read
                            .state_only()
                            .read()?
                            .agent_branch(AgentId::Main)
                            .map(|thread| thread.settings())
                            .unwrap_or_default())
                    })
                    .await?;
                let (project, _) = self
                    .project_context(&address.session, Some(address.thread))
                    .await?;
                let config = project
                    .config
                    .lock()
                    .expect("config mutex poisoned")
                    .clone();
                let defaults = self.resolve_creator_settings(None, &config, &project)?;
                Arc::new(StdMutex::new(
                    head::prepare(defaults, &settings, &self.inner.shared, &Default::default())
                        .await?,
                ))
            }
        };
        self.accounts_for_run(run, provider).await
    }

    /// Every session of the host's store, on-disk ones as well
    /// as live ones. The discovery surface: there is no separate on-disk
    /// listing.
    ///
    /// An enumeration point, so an explicit listing shows a session
    /// a sibling process left in the directory even though no refresh would
    /// have gone looking for it.
    pub async fn sessions(&self) -> Result<SessionList, HostError> {
        self.alive()?;
        self.enumerate().await?;
        Ok(self.directory())
    }

    /// The directory as the host holds it, live sessions' own state merged with
    /// the cold rows as they stand.
    ///
    /// Touches no filesystem: this is what a refresh serves, and it runs on
    /// every published frame.
    fn directory(&self) -> SessionList {
        // Retirement refreshes cold rows before removing a runtime. Take
        // live handles first so that a transition cannot hide the session.
        let live: Vec<_> = self
            .inner
            .sessions
            .slots()
            .values()
            .filter_map(|s| s.live.as_ref().map(LiveEntry::snapshot))
            .collect();
        let cold = self.inner.cold.rows();
        let mut summaries: BTreeMap<String, SessionSummary> = cold
            .into_iter()
            .map(|session| {
                (
                    session.id.clone(),
                    SessionSummary {
                        other_project: session.other_project,
                        id: session.id,
                        threads: session.threads,
                        live: false,
                        working: false,
                        // A cold row carries no position: a list-observed
                        // seq is never a cursor.
                        last_seq: None,
                        last_activity: session.last_activity,
                        tag: session.tag,
                        // Only a gateway names the host a row belongs to.
                        // Every row here is this host's own.
                        host: None,
                        unreachable: false,
                        archived: session.archived,
                    },
                )
            })
            .collect();
        // A live session always wins the id: the cold cache holds the row
        // the store had for it at the last enumeration, and of those two
        // answers only the host's own is current.
        for runtimes in &live {
            let first = &runtimes[0];
            let id = first.id();
            let stored = summaries.remove(id);
            let threads = stored
                .as_ref()
                .map(|row| row.threads.clone())
                .unwrap_or_default();
            let mut summary = summarize(first, threads);
            if let Some(stored) = stored {
                summary.last_activity = summary.last_activity.max(stored.last_activity);
                summary.tag = stored.tag;
                summary.archived = stored.archived;
            }
            for runtime in runtimes.iter().skip(1) {
                let thread = summarize(runtime, std::mem::take(&mut summary.threads));
                summary.threads = thread.threads;
                summary.working |= thread.working;
                summary.last_activity = summary.last_activity.max(thread.last_activity);
                summary.last_seq = summary.last_seq.max(thread.last_seq);
            }
            summaries.insert(id.to_owned(), summary);
        }
        let mut sessions: Vec<SessionSummary> = summaries.into_values().collect();
        sessions.sort_by(|left, right| aj_session::newest_session_first(&left.id, &right.id));
        // No hosts: a plain host serves one working directory, and the field
        // is a gateway's.
        SessionList {
            sessions,
            hosts: Vec::new(),
        }
    }

    /// How many times the list publisher has woken to compose the directory.
    ///
    /// An unchanged directory publishes no frame, so frames cannot show a
    /// wake that was spent on nothing. This can.
    #[cfg(any(test, feature = "test-support"))]
    pub fn list_builds(&self) -> u64 {
        self.inner.list_builds.load(Ordering::Relaxed)
    }

    /// How many times the host has read its session store's listing: once
    /// per enumeration point.
    ///
    /// The refresh contract is about the store reads a refresh does *not*
    /// do, which the frames it produces cannot show, so this is the
    /// seam the tests assert on.
    #[cfg(any(test, feature = "test-support"))]
    pub fn store_listings(&self) -> u64 {
        self.inner.cold.listings()
    }

    /// The directory as the host publishes it, without enumerating.
    ///
    /// [`Self::sessions`] is an enumeration point, so a test that wants to know
    /// what the host is publishing right now cannot ask through it: the ask
    /// would itself refresh what it is asking about. This is the same snapshot
    /// a `list` frame carries.
    #[cfg(any(test, feature = "test-support"))]
    pub fn published_directory(&self) -> SessionList {
        self.directory()
    }

    /// Offer one frame through the production live fan-out.
    ///
    /// Composed attach tests use this seam to place a delayed forwarder
    /// delivery after subscriber registration while the same durable event is
    /// already present in the attach snapshot. The frame still crosses the
    /// real attaching-state drop rule, live queue, boundary filter, and
    /// post-`CaughtUp` release.
    #[cfg(any(test, feature = "test-support"))]
    pub fn publish_live_frame_for_test(&self, frame: Frame) {
        self.inner.shared.fanout.publish(frame);
    }

    /// How many membership questions the host has put to its session store.
    ///
    /// A wire-supplied id is validated against the id grammar and rejected
    /// before it reaches any path construction or store lookup. An id the
    /// grammar turns away and one the store does not hold answer the same 404,
    /// so only this tells them apart.
    #[cfg(any(test, feature = "test-support"))]
    pub fn store_membership_lookups(&self) -> u64 {
        self.inner.cold.membership_lookups()
    }

    /// Re-read the store into the cold cache. The enumeration point.
    async fn enumerate(&self) -> Result<(), HostError> {
        // The read blocks on the database and the filesystem, so it runs off
        // the runtime's threads.
        let cold = Arc::clone(&self.inner.cold);
        let scanned = tokio::task::spawn_blocking(move || cold.enumerate()).await;
        // Marked whatever the scan found, and whether or not it succeeded. What
        // it discovered has to reach the next published frame, and an
        // enumeration point is also where a subscriber that has seen no
        // directory yet gets one, which suppression leaves to the mark.
        self.inner.shared.fanout.mark_list_dirty();
        scanned
            .map_err(|err| HostError::Internal(Box::new(err)))?
            .map_err(|err| HostError::Internal(Box::new(err)))
    }

    /// Read at most `TASK_OUTPUT_CHUNK_BYTES` raw bytes from a retained task's
    /// spill file, or a Code Mode cell's append-only observed textual output.
    /// The offset must not exceed its captured length. No task archive is
    /// consulted and rolling tails are never substituted for full output.
    pub async fn task_output(
        &self,
        session: &str,
        thread: Option<aj_session::ThreadId>,
        task: TaskId,
        offset: u64,
    ) -> Result<aj_wire::TaskOutput, HostError> {
        self.alive()?;
        validate_session_id(session)?;
        // An explicitly addressed live reader polls without touching the store.
        // Never open a cold thread or scan siblings for a matching task number.
        let runtime = thread.and_then(|id| {
            self.inner
                .sessions
                .slots()
                .get(session)?
                .live
                .as_ref()?
                .thread(id)
        });
        let runtime = match runtime {
            Some(runtime) => runtime,
            None => {
                let runtimes = self.inner.sessions.runtimes(session);
                let live = !runtimes.is_empty();
                let host = self.clone();
                let session = session.to_owned();
                let target = tokio::task::spawn_blocking(move || {
                    host.validate_target(&session, thread, live, thread.is_none())
                })
                .await
                .map_err(internal)??;
                runtimes
                    .into_iter()
                    .find(|r| r.thread() == target)
                    .ok_or(HostError::UnknownTask(task))?
            }
        };
        let registry = &runtime.core.task_registry;
        if registry.summary(task).is_some_and(|summary| {
            matches!(summary.kind, aj_agent::tool::TaskKind::CodeMode { .. })
        }) {
            let (status, read) = registry.read(task).ok_or(HostError::UnknownTask(task))?;
            let report = read.report.unwrap_or_default();
            let total_bytes = u64::try_from(report.len()).unwrap_or(u64::MAX);
            let start = usize::try_from(offset)
                .ok()
                .filter(|offset| *offset <= report.len())
                .ok_or_else(|| {
                    HostError::Invalid(format!(
                        "task output offset {offset} exceeds current length {total_bytes}"
                    ))
                })?;
            let end = start
                .saturating_add(aj_wire::TASK_OUTPUT_CHUNK_BYTES)
                .min(report.len());
            return Ok(aj_wire::TaskOutput {
                id: task,
                status,
                offset,
                total_bytes,
                bytes: report.as_bytes()[start..end].to_vec(),
            });
        }
        // Only the bytes asked for are read: a snapshot would read the end
        // of the file as well, on every poll of an open viewer.
        let (status, path) = registry
            .spill_path(task)
            .ok_or(HostError::UnknownTask(task))?;
        let path = path.ok_or_else(|| {
            HostError::Unsupported(format!(
                "full output unavailable for task {task}: no spill file"
            ))
        })?;
        tokio::task::spawn_blocking(move || {
            use std::io::{Read, Seek, SeekFrom};

            let unavailable = |err: std::io::Error| {
                HostError::Unsupported(format!("full output unavailable for task {task}: {err}"))
            };
            let mut file = std::fs::File::open(path).map_err(unavailable)?;
            let metadata = file.metadata().map_err(unavailable)?;
            if !metadata.is_file() {
                return Err(HostError::Unsupported(format!(
                    "full output unavailable for task {task}: spill is not a regular file"
                )));
            }
            let total_bytes = metadata.len();
            if offset > total_bytes {
                return Err(HostError::Invalid(format!(
                    "task output offset {offset} exceeds current length {total_bytes}"
                )));
            }
            // Bound both allocation and reading by the captured length, even
            // if the running task appends while this read is in progress.
            let length = usize::try_from(total_bytes - offset)
                .unwrap_or(usize::MAX)
                .min(aj_wire::TASK_OUTPUT_CHUNK_BYTES);
            file.seek(SeekFrom::Start(offset)).map_err(unavailable)?;
            let mut bytes = vec![0; length];
            file.read_exact(&mut bytes).map_err(unavailable)?;
            Ok(aj_wire::TaskOutput {
                id: task,
                status,
                offset,
                total_bytes,
                bytes,
            })
        })
        .await
        .map_err(|err| HostError::Internal(Box::new(err)))?
    }

    /// Scan the named stored logs without materializing or locking them. An
    /// id this store does not have, cannot read, or could never hold is left
    /// out rather than failing the batch: the directory the ids came from is
    /// refreshed separately. Dropping this future cancels the blocking reader.
    pub async fn session_previews_for(
        &self,
        sessions: &[String],
    ) -> Result<Vec<aj_session::SessionPreview>, HostError> {
        let persistence = self.inner.persistence.clone();
        let sessions = sessions.to_vec();
        let cancel = CancellationToken::new();
        let _guard = cancel.clone().drop_guard();
        tokio::task::spawn_blocking(move || {
            let mut previews = Vec::with_capacity(sessions.len());
            for session in &sessions {
                if cancel.is_cancelled() {
                    break;
                }
                if let Ok(Some(owner)) = persistence.owning_project(session)
                    && let Ok(Some(preview)) =
                        owner.session_preview(session, &|| cancel.is_cancelled())
                {
                    previews.push(preview);
                }
            }
            previews
        })
        .await
        .map_err(|err| HostError::Internal(Box::new(err)))
    }

    /// Read submitted prompts without materializing sessions. `Some(session)`
    /// selects its workspace, `None` selects every workspace in this host's
    /// sessions store. `updates` receives replacement snapshots during the
    /// scan, so a reader can paint before it finishes. Dropping the future
    /// cancels the blocking reader.
    pub async fn prompt_history(
        &self,
        session: Option<&str>,
        updates: tokio::sync::watch::Sender<aj_wire::PromptHistory>,
    ) -> Result<aj_wire::PromptHistory, HostError> {
        if let Some(session) = session {
            validate_session_id(session)?;
        }
        // A newly created live session can have no log file yet. It still
        // identifies this workspace and may recall prompts from older logs.
        let live = match session {
            Some(session) => self
                .inner
                .sessions
                .slots()
                .get(session)
                .is_some_and(|s| s.live.is_some()),
            None => false,
        };
        let persistence = match session {
            Some(id) => self.store_for(id)?,
            None => self.inner.persistence.clone(),
        };
        let session = session.map(str::to_string);
        let host = self
            .inner
            .name
            .clone()
            .unwrap_or_else(|| self.inner.host_id.clone());
        let cancel = CancellationToken::new();
        let _guard = cancel.clone().drop_guard();
        tokio::task::spawn_blocking(move || {
            if let Some(session) = &session
                && !live
                && persistence
                    .session_metadata(session)
                    .map_err(|error| HostError::Internal(Box::new(error)))?
                    .is_none()
            {
                return Err(HostError::UnknownSession(session.clone()));
            }
            let all = session.is_none();
            let mut history = aj_wire::PromptHistory::default();
            if let Err(err) = aj_session::prompt_history::recent_history_streaming(
                &persistence,
                all,
                aj_wire::PROMPT_HISTORY_LIMIT,
                &|| cancel.is_cancelled(),
                &mut |prompts| {
                    history.prompts = prompts
                        .into_iter()
                        .map(crate::prompt_history::to_wire)
                        .collect();
                    updates.send_if_modified(|current| {
                        if *current == history {
                            return false;
                        }
                        *current = history.clone();
                        true
                    });
                },
            ) {
                history.incomplete.push(aj_wire::HostFailure {
                    host,
                    message: err.to_string(),
                });
            }
            Ok(history)
        })
        .await
        .map_err(|err| HostError::Internal(Box::new(err)))?
    }

    /// Usage for the addressed session's host, not the session's token totals.
    /// The session only routes the request, so it is validated but not
    /// materialized before credentials are touched.
    pub async fn provider_usage(
        &self,
        session: &str,
    ) -> Result<aj_wire::ProviderUsageReport, HostError> {
        self.live_or_cold(session).await?;
        Ok(self
            .inner
            .usage_sources
            .collect(&self.inner.shared.auth)
            .await)
    }

    /// Spend a host credit for the exact report-issued account claim. The provider
    /// revalidates identity against host credentials, never the current selection.
    pub async fn reset_provider_usage(
        &self,
        session: &str,
        request: &aj_wire::UsageResetRequest,
    ) -> Result<aj_wire::UsageResetResponse, HostError> {
        self.live_or_cold(session).await?;
        Ok(self
            .inner
            .usage_sources
            .reset(&self.inner.shared.auth, request)
            .await)
    }

    /// Aggregate facts of the whole session, read from the store without
    /// opening it (see [`Self::read`]).
    pub async fn session_info(&self, session: &str) -> Result<aj_session::SessionStats, HostError> {
        self.read_group(session, |read| read.stats()).await
    }

    /// Session totals with the settings and environment of the addressed thread.
    pub async fn thread_session_info(
        &self,
        address: &aj_wire::ThreadAddress,
    ) -> Result<aj_session::SessionStats, HostError> {
        self.read_branch(address, |read| read.stats())
            .await
            .map(|(stats, _)| stats)
    }

    /// One page of `agent`'s history before position `before`, as entries,
    /// starting at one of its messages at least `limit` entries back. Read
    /// from the store without opening the session (see [`Self::read`]).
    ///
    /// The page is of the selected thread, and carries the epoch of the
    /// session this host runs. A session it does not run has no epoch, so
    /// its page carries an empty one, which no attached client holds.
    pub async fn history(
        &self,
        session: &str,
        agent: AgentId,
        before: u64,
        limit: u64,
    ) -> Result<aj_wire::HistoryPage, HostError> {
        let limit = limit.min(MAX_HISTORY_PAGE);
        let page = move |read: ThreadRead| read.for_client().page(agent, before, limit);
        let (page, epoch) = self.read(session, page).await?;
        let page = page.sent();
        Ok(aj_wire::HistoryPage { epoch, page })
    }

    /// Render the whole session as HTML, read from the store without
    /// opening it (see [`Self::read`]). This returns content only and never
    /// writes an export on the host.
    pub async fn export_html(&self, session: &str) -> Result<aj_wire::SessionExport, HostError> {
        self.export_html_at(session, None).await
    }

    /// The same whole-session export, initially showing a client's thread.
    pub async fn export_html_at(
        &self,
        session: &str,
        thread: Option<aj_session::ThreadId>,
    ) -> Result<aj_wire::SessionExport, HostError> {
        let render = move |read: ThreadRead| {
            let html = crate::export::render_session_html_at(&read.whole().read()?, thread);
            Ok(aj_wire::SessionExport { html })
        };
        self.read_group(session, render).await
    }

    /// The selected thread's environment overlay, read from the store
    /// without opening the session (see [`Self::read`]).
    pub async fn environment(&self, session: &str) -> Result<BTreeMap<String, String>, HostError> {
        let environment = |read: ThreadRead| {
            let state = read.state_only().read()?;
            Ok(state.session_env().cloned().unwrap_or_default())
        };
        let (environment, _) = self.read(session, environment).await?;
        Ok(environment)
    }

    /// Account names and selection policy on the host, never bearer material.
    ///
    /// The provider asked about defaults to the one of the session's main
    /// model, and the pin is the session's. A session this host runs
    /// answers both from its run config. Any other session is not opened:
    /// its stored settings are read (see [`Self::read`]) and put on a run
    /// config of its own the way an open puts them, so it answers what an
    /// open would.
    pub async fn accounts(
        &self,
        session: &str,
        provider: Option<&str>,
    ) -> Result<aj_wire::AccountList, HostError> {
        let run_config = match self.live_or_cold(session).await? {
            Some(live) => Arc::clone(&live.core.run_config),
            None => self.stored_run_config(session).await?,
        };
        self.accounts_for_run(run_config, provider).await
    }

    async fn accounts_for_run(
        &self,
        run_config: Arc<StdMutex<RunConfigSnapshot>>,
        provider: Option<&str>,
    ) -> Result<aj_wire::AccountList, HostError> {
        let (provider, selected) = {
            let cfg = run_config.lock().expect("run config mutex poisoned");
            let provider = provider.unwrap_or(&cfg.main.model_key.0).to_string();
            let selected = cfg.accounts.get(&provider);
            (provider, selected)
        };
        let provider = provider.as_str();
        let auth = &self.inner.shared.auth;
        let (default, accounts) = match auth
            .accounts(provider)
            .await
            .map_err(|err| HostError::Internal(err.into()))?
        {
            Some(set) => (
                Some(set.default),
                set.accounts.into_iter().map(|(label, _)| label).collect(),
            ),
            None => (None, Vec::new()),
        };
        let status = crate::auth::provider_status(auth, provider, None).await;
        Ok(aj_wire::AccountList {
            provider: provider.to_string(),
            selected,
            default,
            accounts,
            override_active: auth.has_runtime_override(provider).await,
            source: status.summary,
        })
    }

    /// The run config an open of the stored `session` would give it,
    /// without opening it: the host's defaults with the settings stored on
    /// the thread an open would land on, restored by the open's own
    /// restore. Nothing holds it afterwards.
    async fn stored_run_config(
        &self,
        session: &str,
    ) -> Result<Arc<StdMutex<RunConfigSnapshot>>, HostError> {
        let settings = |read: ThreadRead| {
            let thread = read.state_only().read()?.agent_branch(AgentId::Main);
            Ok(thread.map(|thread| thread.settings()))
        };
        let (settings, _) = self.read(session, settings).await?;
        let (project, _) = self.project_context(session, None).await?;
        let config = project
            .config
            .lock()
            .expect("config mutex poisoned")
            .clone();
        let run = self.resolve_creator_settings(None, &config, &project)?;
        let run = Arc::new(StdMutex::new(run));
        match (settings, &self.inner.shared.restore) {
            (Some(settings), Some(restore)) => {
                crate::session_setup::restore_session_settings(&run, &settings, restore);
            }
            (Some(settings), None) => {
                let run = run.lock().expect("run config mutex poisoned");
                run.accounts.replace(settings.accounts);
            }
            (None, _) => {}
        }
        Ok(run)
    }

    /// Direct handles into a live session, for an in-process client. See
    /// [`LocalHandles`].
    pub async fn local_handles(&self, session: &str) -> Result<LocalHandles, HostError> {
        let live = self.live(session).await?;
        Ok(Self::handles_of(&live))
    }

    pub async fn thread_local_handles(
        &self,
        address: &aj_wire::ThreadAddress,
    ) -> Result<LocalHandles, HostError> {
        let (_sessions, live) = self.live_branch_locked(address).await?;
        Ok(Self::handles_of(&live))
    }

    fn handles_of(live: &ThreadRuntime) -> LocalHandles {
        LocalHandles {
            config: Arc::clone(&live.project.config),
            config_layers: Arc::clone(&live.project.layers),
            session_id: live.id().to_string(),
            task_registry: live.core.task_registry.clone(),
            registry: live.core.registry.clone(),
            log: Arc::clone(&live.core.log),
            run_config: Arc::clone(&live.core.run_config),
            sub_overrides: Arc::clone(&live.core.sub_overrides),
            env: live.core.env.clone(),
            #[cfg(any(test, feature = "test-support"))]
            journal: live.core.journal.clone(),
            #[cfg(any(test, feature = "test-support"))]
            agent: Arc::clone(&live.core.agent),
            restore_notices: live.core.restore_notices.clone(),
        }
    }

    /// Tear every live session down and close every client stream.
    ///
    /// Each session is stopped as a host that died stops it (see the
    /// driver's `wind_down`), behind a command it is in the middle of.
    /// Sessions wind down concurrently. Their advisory locks remain held
    /// until their detached work has let go. This call has no
    /// overall timeout: a frontend that must stop waiting owns that policy, and
    /// cannot treat cancelling this await as completion of session cleanup.
    /// Every caller waits for the same teardown, even if an earlier caller was
    /// cancelled. Later requests fail instead of rebuilding sessions.
    pub async fn shutdown(&self) {
        let start = {
            let mut state = self
                .inner
                .shutdown
                .lock()
                .expect("host shutdown mutex poisoned");
            if state.started {
                false
            } else {
                // Set before the owner can await anything, so a request cannot
                // materialize a session behind teardown.
                state.started = true;
                self.inner.shut_down.store(true, Ordering::Release);
                true
            }
        };
        if start {
            // Teardown belongs to the host, not to whichever frontend first
            // awaited it. Every caller waits on the same completion fact, and
            // cancelling one caller leaves all joins with this owned task.
            let host = self.clone();
            tokio::spawn(async move {
                host.shutdown_owned().await;
                host.inner
                    .shutdown
                    .lock()
                    .expect("host shutdown mutex poisoned")
                    .complete = true;
                host.inner.shutdown_changed.notify_waiters();
            });
        }

        loop {
            let changed = self.inner.shutdown_changed.notified();
            if self
                .inner
                .shutdown
                .lock()
                .expect("host shutdown mutex poisoned")
                .complete
            {
                return;
            }
            changed.await;
        }
    }

    async fn shutdown_owned(&self) {
        let _finish = ShutdownFinish(&self.inner);
        // Stop producers before any advisory lock can be released. Completed
        // blocks still deliver their queued terminal frames before fanout EOF.
        self.inner.shared.fanout.stop_blocks();
        // Stop new work immediately, even when a sibling session is
        // still opening. No new reservation can pass the admission check.
        let gates: Vec<_> = self
            .inner
            .sessions
            .slots()
            .iter()
            .map(|(id, slot)| {
                if let Some(entry) = &slot.live {
                    for thread in entry.runtimes() {
                        thread.session.start_draining();
                    }
                }
                (id.clone(), Arc::clone(&slot.gate))
            })
            .collect();
        let mut joins = tokio::task::JoinSet::new();
        for (id, gate) in gates {
            let registry = Arc::clone(&self.inner.sessions);
            joins.spawn(async move {
                // Installation or retirement finishes before we take the
                // owner. join also drains any runtimes installed meanwhile.
                let _guard = gate.lock().await;
                let entry = registry.slots().remove(&id).and_then(|slot| slot.live);
                if let Some(entry) = entry {
                    entry.join().await;
                }
            });
        }
        // A create not yet assigned an ID cannot install after shutdown.
        drop(self.inner.minting.write().await);
        while let Some(joined) = joins.join_next().await {
            if let Err(error) = joined {
                tracing::warn!("session shutdown failed: {error}");
            }
        }
    }

    /// Do not queue the sweeper behind a busy session. A later tick can
    /// retry, and runtime identity prevents retiring a replacement runtime.
    fn release_if_idle(&self, runtime: &Arc<ThreadRuntime>, worked: Instant) {
        let session = runtime.id();
        let permit = {
            let slots = self.inner.sessions.slots();
            let Some(slot) = slots.get(session) else {
                return;
            };
            if self.alive().is_err()
                || !slot
                    .live
                    .as_ref()
                    .is_some_and(|entry| entry.runtimes().any(|t| Arc::ptr_eq(&t.session, runtime)))
            {
                return;
            }
            let Ok(guard) = Arc::clone(&slot.gate).try_lock_owned() else {
                return;
            };
            Reservation {
                registry: Arc::clone(&self.inner.sessions),
                id: session.into(),
                _gate: guard,
            }
        };
        let host = self.clone();
        let runtime = Arc::clone(runtime);
        tokio::spawn(async move {
            host.retire(permit, runtime, worked).await;
        });
    }

    async fn retire(&self, permit: Reservation, runtime: Arc<ThreadRuntime>, worked: Instant) {
        let session = &permit.id;
        let Some(resources) = permit.resources() else {
            return;
        };
        let failed = resources.stopped.is_cancelled() || resources.journal.is_closed();
        drop(resources);
        if !failed {
            let (reply, outcome) = oneshot::channel();
            if runtime.send(Request::Release { reply, worked })
                && matches!(outcome.await, Ok(ReleaseOutcome::Declined))
            {
                return;
            }
        }
        // Keep the installed view until its durable replacement is visible.
        if let Err(err) = self.enumerate().await {
            tracing::warn!(session, "could not re-read the store for a release: {err}");
        }
        let (retired, last) = permit.update(|live| {
            if failed {
                return (None, live.take());
            }
            let entry = live.as_mut().expect("reserved live session");
            let index = entry
                .threads
                .iter()
                .position(|t| Arc::ptr_eq(&t.session, &runtime))
                .expect("reserved runtime");
            let retired = entry.threads.remove(index);
            let last = if entry.threads.is_empty() {
                live.take()
            } else {
                None
            };
            (Some(retired), last)
        });
        if let Some(runtime) = retired {
            let _ = runtime.driver.await;
        }
        if let Some(entry) = last {
            entry.join().await;
        }
        self.inner.shared.fanout.request_list_publish();
    }

    /// Refuse a request that arrived after [`Self::shutdown`].
    ///
    /// Without this every path through [`Self::live`] would happily rebuild
    /// a session the host just tore down: it would re-take the session's
    /// advisory lock and sit behind a driver nobody will ever send
    /// `Shutdown` to. Reachable from a request in flight when SIGTERM
    /// lands.
    fn alive(&self) -> Result<(), HostError> {
        if self.inner.shut_down.load(Ordering::Acquire) {
            return Err(HostError::Conflict {
                reason: "the host is shut down".to_string(),
            });
        }
        Ok(())
    }

    /// Resolve a navigation target without starting an agent or repairing turns.
    /// None denotes an unsaved original-session draft only.
    pub async fn open_target(
        &self,
        session: &str,
        thread: Option<aj_session::ThreadId>,
    ) -> Result<Option<aj_session::ThreadId>, HostError> {
        validate_session_id(session)?;
        let permit = self.reserve(session).await?;
        let live = permit.update(|entry| entry.is_some());
        self.validate_target(session, thread, live, false)
    }

    fn validate_target(
        &self,
        session: &str,
        thread: Option<aj_session::ThreadId>,
        live: bool,
        require_single: bool,
    ) -> Result<Option<aj_session::ThreadId>, HostError> {
        validate_session_id(session)?;
        if !live && !self.on_disk(session)? {
            return Err(HostError::UnknownSession(session.into()));
        }
        let threads = self
            .store_for(session)?
            .user_threads(session)
            .map_err(internal)?;
        if threads.as_ref().is_some_and(Vec::is_empty) {
            return Err(HostError::Internal(
                "stored session has no user thread".into(),
            ));
        }
        let threads = threads.unwrap_or_default();
        if require_single && threads.len() > 1 {
            return Err(HostError::Invalid(
                "This session has multiple threads. Address the thread explicitly.".into(),
            ));
        }
        match thread {
            Some(id) if !threads.contains(&id) => Err(HostError::UnknownThread(id)),
            Some(id) => Ok(Some(id)),
            None => Ok(threads.first().copied()),
        }
    }

    /// The live session for `session`, materializing it when it is only on
    /// disk. For an attach and for the requests that need the running
    /// session. A request that only reads the session uses [`Self::read`].
    async fn live(&self, session: &str) -> Result<Arc<ThreadRuntime>, HostError> {
        let (sessions, live) = self.open_locked(session, None, false).await?;
        drop(sessions);
        Ok(live)
    }

    /// The live session for `session`, with its reservation still held.
    ///
    /// A caller that has to queue something on the session's driver keeps the
    /// reservation until it has (see [`Self::command`]): letting go first would let a
    /// release land in between and take the driver with it.
    async fn live_branch_locked(
        &self,
        address: &aj_wire::ThreadAddress,
    ) -> Result<(Reservation, Arc<ThreadRuntime>), HostError> {
        self.open_locked(&address.session, Some(address.thread), false)
            .await
    }

    async fn open_locked(
        &self,
        session: &str,
        thread: Option<aj_session::ThreadId>,
        require_single: bool,
    ) -> Result<(Reservation, Arc<ThreadRuntime>), HostError> {
        validate_session_id(session)?;
        let permit = self.reserve(session).await?;
        let resources = permit.resources();
        let healthy = resources
            .as_ref()
            .is_some_and(|owner| !owner.stopped.is_cancelled() && !owner.journal.is_closed());
        if healthy && let Some(runtime) = permit.runtime(thread) {
            return Ok((permit, runtime));
        }
        let target = self.validate_target(session, thread, resources.is_some(), require_single)?;
        drop(resources);
        if healthy && let Some(runtime) = permit.runtime(target) {
            return Ok((permit, runtime));
        }
        // Transfer the reservation to the host before recovery. Dropping
        // the request detaches the waiter, not the build. A second opener
        // and shutdown both wait for installation or cleanup.
        let host = self.clone();
        tokio::spawn(async move {
            let live = host
                .materialize(Some(&permit), target, (None, None, None))
                .await?;
            Ok((permit, live))
        })
        .await
        .map_err(internal)?
    }

    async fn materialize_branch(
        &self,
        permit: &Reservation,
        address: &aj_wire::ThreadAddress,
        prepared: Option<RunConfigSnapshot>,
    ) -> Result<Arc<ThreadRuntime>, HostError> {
        let resources = permit
            .resources()
            .ok_or_else(|| HostError::UnknownSession(address.session.clone()))?;
        let (project, _) = self
            .project_context(&address.session, Some(address.thread))
            .await?;
        let journal = resources.journal.clone();
        let thread = address.thread;
        let guard = Arc::clone(&resources);
        let handle = tokio::runtime::Handle::current();
        let journal = tokio::task::spawn_blocking(move || {
            let _guard = guard;
            handle.block_on(journal.branch(thread))
        })
        .await
        .map_err(internal)?
        .map_err(internal)?;
        // A first commit can install the draft's durable binding while this
        // open waits for the writer. It is still the original runtime, not a
        // second owner to construct for the newly visible database address.
        if let Some(runtime) = permit.runtime(Some(thread)) {
            return Ok(runtime);
        }
        let config = project
            .config
            .lock()
            .expect("config mutex poisoned")
            .clone();
        let mut run = match prepared {
            Some(run) => run,
            None => {
                let read = journal.lock().await.branch_read(AgentId::Main).state_only();
                let snapshot = tokio::task::spawn_blocking(move || read.read())
                    .await
                    .map_err(internal)?
                    .map_err(internal)?;
                let settings = snapshot
                    .agent_branch(AgentId::Main)
                    .map(|thread| thread.settings())
                    .unwrap_or_default();
                let defaults = self.resolve_creator_settings(None, &config, &project)?;
                head::prepare(defaults, &settings, &self.inner.shared, &Default::default()).await?
            }
        };
        run.tasks_dir = Some(self.inner.persistence.tasks_dir());
        let log = Arc::clone(&resources.log);
        let ids = resources.sub_agent_ids.clone();
        let restore = self.inner.shared.restore.clone();
        let guard = Arc::clone(&resources);
        let handle = tokio::runtime::Handle::current();
        let core = tokio::task::spawn_blocking(move || {
            // Blocking recovery cannot be cancelled. Keep writer ownership until it ends.
            let _guard = guard;
            handle.block_on(SessionCore::build_branch(
                &config,
                run,
                log,
                journal,
                ids,
                restore.as_ref(),
            ))
        })
        .await
        .map_err(internal)?
        .map_err(|error| HostError::Internal(error.into()))?;
        let store = resources.owner.clone();
        let summary = store
            .branches(&address.session)
            .map_err(internal)?
            .into_iter()
            .find(|thread| thread.id == address.thread)
            .ok_or_else(|| HostError::UnknownThread(address.thread))?;
        let runtime = self
            .drive_branch(
                core,
                summary.tag,
                summary.archived,
                (
                    summary.last_seq,
                    summary.last_activity,
                    store
                        .session_metadata(&address.session)
                        .map_err(internal)?
                        .ok_or_else(|| {
                            HostError::Internal("stored session has no metadata".into())
                        })?
                        .modified_at,
                ),
                resources,
                project,
                store.project_id() != self.inner.persistence.project_id(),
            )
            .await;
        let live = Arc::clone(&runtime.session);
        permit.update(|entry| {
            entry
                .as_mut()
                .expect("reserved session")
                .threads
                .push(runtime)
        });
        self.inner.shared.fanout.request_list_publish();
        Ok(live)
    }

    /// The live session for `session`, or `None` when the store knows it but
    /// this host has not materialized it.
    ///
    /// The read path. A read must not materialize, because doing
    /// so resumes the log, rebuilds the agent environment and takes the
    /// session's advisory lock, all to answer a question the store answers
    /// (see [`Self::read`]) or whose answer for a cold session is
    /// "nothing".
    async fn live_or_cold(&self, session: &str) -> Result<Option<Arc<ThreadRuntime>>, HostError> {
        self.alive()?;
        validate_session_id(session)?;
        let runtimes = self.inner.sessions.runtimes(session);
        if !runtimes.is_empty() {
            if let Some(draft) = runtimes.iter().find(|r| r.thread().is_none()) {
                return Ok(Some(Arc::clone(draft)));
            }
            let host = self.clone();
            let id = session.to_owned();
            let target =
                tokio::task::spawn_blocking(move || host.validate_target(&id, None, true, false))
                    .await
                    .map_err(internal)??;
            return Ok(runtimes.into_iter().find(|r| r.thread() == target));
        }
        if !self.on_disk(session)? {
            return Err(HostError::UnknownSession(session.to_string()));
        }
        Ok(None)
    }

    /// Answer a request that only reads `session`: run `answer` over the
    /// read of the main agent's thread, off the async threads, and return
    /// it with the session's epoch.
    ///
    /// A read never opens a session. An open settles what an earlier host
    /// left, takes the session's lock and watches its tasks, none of which
    /// looking at a session may cause.
    ///
    /// - A session this host runs has its read planned by its log, under
    ///   the log lock and together with its fixed runtime epoch. That read
    ///   is of the initial/default thread, and
    ///   ends with the entries of a draft the main agent is on, which
    ///   only this host's memory holds. A history page leaves them out.
    /// - Any other session is read as the store holds it, on the thread an
    ///   open would land on, with an empty epoch. Nothing is repaired: an
    ///   interrupted turn shows its tool calls without results. Whoever
    ///   holds the session's lock, the read answers.
    ///
    /// Both run the same read of the store on a connection of its own,
    /// with no lock of this host held.
    async fn read<T: Send + 'static>(
        &self,
        session: &str,
        answer: impl FnOnce(ThreadRead) -> Result<T, aj_session::SessionError> + Send + 'static,
    ) -> Result<(T, String), HostError> {
        let planned = match self.live_or_cold(session).await? {
            Some(live) => {
                let log = live.core.journal.lock().await;
                Some((log.branch_read(AgentId::Main), live.status().epoch.clone()))
            }
            None => None,
        };
        let (persistence, session) = (self.store_for(session)?, session.to_string());
        let answered = tokio::task::spawn_blocking(move || {
            let (read, epoch) = match planned {
                Some(planned) => planned,
                None => (
                    ThreadRead::of_stored(&persistence, &session)?,
                    String::new(),
                ),
            };
            Ok((answer(read)?, epoch))
        });
        match answered
            .await
            .map_err(|err| HostError::Internal(Box::new(err)))?
        {
            Ok(answered) => Ok(answered),
            Err(err @ aj_session::SessionError::NotStored(_)) => {
                Err(HostError::Unsupported(err.to_string()))
            }
            Err(err) => Err(HostError::Internal(Box::new(err))),
        }
    }

    /// Whole-session reads have no client-selected thread. Their default
    /// leaf comes from the store, identically for live and cold sessions.
    async fn read_group<T: Send + 'static>(
        &self,
        session: &str,
        answer: impl FnOnce(ThreadRead) -> Result<T, aj_session::SessionError> + Send + 'static,
    ) -> Result<T, HostError> {
        let draft = match self.live_or_cold(session).await? {
            Some(live) => !live.core.journal.lock().await.is_durable(),
            None => false,
        };
        if draft {
            return self.read(session, answer).await.map(|(value, _)| value);
        }
        let store = self.store_for(session)?;
        let session = session.to_owned();
        tokio::task::spawn_blocking(move || answer(ThreadRead::of_stored(&store, &session)?))
            .await
            .map_err(internal)?
            .map_err(|error| match error {
                error @ aj_session::SessionError::NotStored(_) => {
                    HostError::Unsupported(error.to_string())
                }
                error => internal(error),
            })
    }

    /// Drafts have no owner in the database yet and always start here.
    fn store_for(&self, id: &str) -> Result<ProjectSessions, HostError> {
        Ok(self
            .inner
            .persistence
            .owning_project(id)
            .map_err(internal)?
            .unwrap_or_else(|| self.inner.persistence.clone()))
    }

    /// Take a session's advisory lock, refusing when another writer holds
    /// it.
    fn acquire(&self, store: &ProjectSessions, id: &str) -> Result<SessionLock, HostError> {
        let taken = SessionLock::try_acquire(store, id, &self.inner.host_id)
            .map_err(|err| HostError::Internal(Box::new(err)))?;
        taken.ok_or_else(|| HostError::Locked {
            session: id.to_string(),
            // Read only on the refusal path, and the record is cleared on
            // release, so what it names is a holder that has the lock now.
            holder: SessionLock::holder(store, id),
        })
    }

    /// Recheck ownership under the lock: deletion and reimport can move the
    /// same UUID between projects while we are acquiring its old lock.
    fn claim(&self, id: &str) -> Result<(ProjectSessions, Arc<SessionLock>), HostError> {
        let store = self.store_for(id)?;
        let lock = self.acquire(&store, id)?;
        if !store.in_database(id).map_err(internal)? {
            return Err(HostError::UnknownSession(id.into()));
        }
        Ok((store, Arc::new(lock)))
    }

    /// Resolves creator overrides into a complete per-session run config.
    fn resolve_creator_settings(
        &self,
        settings: Option<&SessionSettings>,
        config: &Config,
        project: &ProjectContext,
    ) -> Result<RunConfigSnapshot, HostError> {
        let defaults = &self.inner.run_config_defaults;
        let run = if let Some((main, oracle)) = &project.endpoints {
            let mut snapshot = config.clone();
            snapshot.model_url.clone_from(main);
            snapshot.oracle_model_url.clone_from(oracle);
            defaults.resolve_in_project(&snapshot, &self.inner.shared.auth)
        } else {
            defaults.resolve(config, &self.inner.shared.auth)
        }
        .map_err(|err| HostError::Unsupported(err.to_string()))?;
        apply_settings(
            run,
            settings,
            &self.inner.shared.catalog,
            &self.inner.shared.auth,
            false,
        )
    }

    /// Return the live session for `id`, creating it (when `id` is `None`)
    /// or resuming it from disk.
    ///
    /// `id` must already have passed [`validate_session_id`]: this is where a
    /// session id becomes a store path and an advisory lock.
    ///
    /// Existing sessions are reserved through installation. A new draft
    /// acquires its reservation as soon as the store gives it a name.
    async fn materialize(
        &self,
        permit: Option<&Reservation>,
        requested_branch: Option<aj_session::ThreadId>,
        (create_settings, create_session_env, create_tag): (
            Option<SessionSettings>,
            Option<BTreeMap<String, String>>,
            Option<String>,
        ),
    ) -> Result<Arc<ThreadRuntime>, HostError> {
        let id = permit.map(|p| p.id.as_str());
        if let Some(permit) = permit {
            let id = &permit.id;
            if let Some(resources) = permit.resources() {
                if !resources.stopped.is_cancelled() && !resources.journal.is_closed() {
                    let thread = requested_branch
                        .ok_or_else(|| HostError::Internal("missing stored thread".into()))?;
                    return self
                        .materialize_branch(
                            permit,
                            &aj_wire::ThreadAddress {
                                session: id.clone(),
                                thread,
                            },
                            None,
                        )
                        .await;
                }
                drop(resources);
                let entry = permit.update(Option::take).expect("reserved session");
                entry.join().await;
            }
            if !self.on_disk(id)? {
                return Err(HostError::UnknownSession(id.to_string()));
            }
        }
        // Acquire the lock before recovery can append synthesized tool results.
        // A create has nothing on disk to read or repair, and it mints its
        // id by an atomic `create_new` claim on that id's lock-file path,
        // so no other writer can be holding the lock it takes below.
        let (store, claimed) = match id {
            Some(id) => {
                let (store, lock) = self.claim(id)?;
                (store, Some(lock))
            }
            None => (self.inner.persistence.clone(), None),
        };
        let spec = match id {
            Some(id) => SessionSpec::Resume {
                session_id: id.to_string(),
                entry: SessionEntry::Switch,
            },
            None => SessionSpec::Create {
                entry: SessionEntry::Startup,
                session_env: create_session_env,
            },
        };
        let (project, cwd) = match id {
            Some(id) => self.project_context(id, requested_branch).await?,
            None => (
                Arc::clone(&self.inner.launch),
                self.inner.working_directory.clone(),
            ),
        };
        let config = project
            .config
            .lock()
            .expect("config mutex poisoned")
            .clone();
        let run_config =
            self.resolve_creator_settings(create_settings.as_ref(), &config, &project)?;
        if let Some(selection) = create_settings
            .as_ref()
            .and_then(|settings| settings.account.as_ref())
        {
            crate::model::validate_account_selection(
                &self.inner.shared.auth,
                &run_config.main.model_key.0,
                selection.name.as_deref(),
            )
            .await
            .map_err(HostError::Invalid)?;
        }
        // The build does blocking I/O: a resume reads the session and the agent
        // environment reads the context files and skills. It runs on the blocking pool
        // so the drivers of the sessions already live keep running
        // meanwhile. Only this session waits for the build.
        let (persistence, restore) = (store.clone(), self.inner.shared.restore.clone());
        // Once per session opening, regardless of which thread opens first.
        crate::session_setup::sweep_task_files_in(&config, &persistence, &cwd);
        let core = if let Some(thread) = requested_branch {
            let session = id.expect("a thread belongs to a stored session").to_owned();
            let store = persistence.clone();
            let guard = claimed.clone();
            let log = tokio::task::spawn_blocking(move || {
                let _guard = guard;
                SessionLog::resume_branch(&store, &session, thread)
            })
            .await
            .map_err(internal)?
            .map_err(internal)?;
            let ids = aj_agent::SubAgentIds::new(log.max_agent_id().unwrap_or_default());
            let log = Arc::new(TokioMutex::new(log));
            let journal = aj_session::Journal::new(Arc::clone(&log));
            let guard = claimed.clone();
            let handle = tokio::runtime::Handle::current();
            let journal = tokio::task::spawn_blocking(move || {
                let _guard = guard;
                handle.block_on(journal.branch(thread))
            })
            .await
            .map_err(internal)?
            .map_err(internal)?;
            let mut run = run_config;
            run.tasks_dir = Some(persistence.tasks_dir());
            let guard = claimed.clone();
            let handle = tokio::runtime::Handle::current();
            tokio::task::spawn_blocking(move || {
                let _guard = guard;
                handle.block_on(SessionCore::build_branch(
                    &config,
                    run,
                    log,
                    journal,
                    ids,
                    restore.as_ref(),
                ))
            })
            .await
            .map_err(internal)?
            .map_err(|error| HostError::Internal(error.into()))?
        } else {
            let guard = claimed.clone();
            tokio::task::spawn_blocking(move || {
                let _guard = guard;
                SessionCore::build(&config, run_config, &persistence, &spec, restore.as_ref())
            })
            .await
            .map_err(internal)?
            .map_err(|error| HostError::Internal(error.into()))?
            .0
        };
        let session_id = core.session_id.clone();
        let lock = match claimed {
            Some(lock) => lock,
            None => Arc::new(self.acquire(&store, &session_id)?),
        };

        // One small read, on a path that has just opened the session. From
        // here the session answers its own label out of memory, so no
        // directory refresh ever asks the store for it. A
        // label we cannot read is not worth failing a materialization over.
        let tag = match store.read_tag(&session_id) {
            // A created session's label waits in its draft and is stored
            // with its first input, so the store has nothing to say yet.
            Ok(None) if id.is_none() && create_tag.is_some() => {
                let set = core
                    .journal
                    .record(|log| log.set_tag(create_tag.as_deref()));
                let set = set.await;
                set.map_err(|err| HostError::Internal(Box::new(err)))?;
                create_tag
            }
            Ok(tag) => tag,
            Err(err) => {
                tracing::warn!(
                    session = session_id,
                    "could not read the session's tag: {err}"
                );
                // A read that failed says nothing about the label, so the
                // session goes live with what the host last knew rather than
                // with "untagged". Recording the failure as untagged would
                // outlive the blip: the row answers from memory for the whole
                // live period.
                self.inner.cold.label(&session_id)
            }
        };
        // One more beside it, and the same reasoning about a read that
        // failed: the session goes live with the bit the host last knew.
        let archived = match store.read_archived(&session_id) {
            Ok(archived) => archived,
            Err(err) => {
                tracing::warn!(
                    session = session_id,
                    "could not read whether the session is archived: {err}"
                );
                self.inner.cold.archived(&session_id)
            }
        };
        let activity = match core.journal.id() {
            Some(thread) => {
                let row = store
                    .branches(&session_id)
                    .map_err(internal)?
                    .into_iter()
                    .find(|row| row.id == thread)
                    .ok_or_else(|| {
                        HostError::Internal("stored thread has no directory metadata".into())
                    })?;
                (
                    row.last_seq,
                    row.last_activity,
                    store
                        .session_metadata(&session_id)
                        .map_err(internal)?
                        .ok_or_else(|| {
                            HostError::Internal("stored session has no metadata".into())
                        })?
                        .modified_at,
                )
            }
            None => {
                let now = Utc::now();
                (0, now, now)
            }
        };
        let minted;
        let permit = match permit {
            Some(p) => p,
            None => {
                minted = self.reserve(&session_id).await?;
                &minted
            }
        };
        self.alive()?;
        let resources = Arc::new(SessionResources {
            journal: core.journal.clone(),
            log: Arc::clone(&core.log),
            sub_agent_ids: core.sub_agent_ids.clone(),
            owner: store.clone(),
            _lock: lock,
            stopped: CancellationToken::new(),
            failure: std::sync::Once::new(),
        });
        let runtime = self
            .drive_branch(
                core,
                tag,
                archived,
                activity,
                Arc::clone(&resources),
                project,
                store.project_id() != self.inner.persistence.project_id(),
            )
            .await;
        let session = Arc::clone(&runtime.session);
        permit.update(|entry| {
            assert!(entry.is_none());
            *entry = Some(LiveEntry {
                resources,
                threads: vec![runtime],
            });
        });
        // Here rather than at the callers: a session goes live through
        // create, attach and command alike, and until a `list` frame says
        // so every other client's directory reports it as on-disk only. An
        // attached-but-idle session emits no events of its own, so nothing
        // else would correct that.
        self.inner.shared.fanout.request_list_publish();
        Ok(session)
    }

    async fn drive_branch(
        &self,
        mut core: SessionCore,
        tag: Option<String>,
        archived: bool,
        (last_seq, branch_activity, last_activity): (u64, DateTime<Utc>, DateTime<Utc>),
        resources: Arc<SessionResources>,
        project: Arc<ProjectContext>,
        other_project: bool,
    ) -> ThreadEntry {
        let session_id = core.session_id.clone();
        core.prepare_host_notices();
        // Subscribe before the supervised driver can start task watchers.
        let (events, persistence_failure) = core.event_stream().await;
        let log = core.journal.lock().await;
        let goal = core.goal.clone();
        let goal_revision = u64::from(core.goal_history);
        let (settings, oracle_settings) = settings_of(&core.run_config);
        let status = ThreadStatus {
            epoch: mint_epoch(),
            // A draft's entries are published when the draft is created.
            last_seq,
            working: false,
            sub_agents: aj_wire::LiveSubAgents::default(),
            task_notifications: Vec::new(),
            draft_context: log.draft_context(),
            session_working: false,
            turn_interrupted: core.journal.turn(AgentId::Main) == TurnState::Interrupted,
            last_turn: None,
            settings,
            oracle_settings,
            goal,
            last_activity,
            branch_activity,
            tag,
            archived,
            last_work: Instant::now(),
        };
        drop(log);
        let (requests_tx, requests) = unbounded_channel();
        let goal_requests = requests_tx.clone();
        let goal_control: aj_agent::goal::GoalControl =
            Arc::new(move |action, cancel, revision| {
                let requests = goal_requests.clone();
                Box::pin(async move {
                    let (reply, result) = oneshot::channel();
                    requests
                        .send(Request::GoalTool {
                            action,
                            cancel,
                            revision,
                            reply,
                        })
                        .map_err(|_| aj_agent::goal::GoalError::Unsupported)?;
                    result
                        .await
                        .map_err(|_| aj_agent::goal::GoalError::Unsupported)?
                })
            });
        {
            let mut agent = core.agent.lock().await;
            agent.enable_wait();
            let goal_inferences = requests_tx.clone();
            agent.set_goal_control(
                goal_control,
                Arc::new(move |cancel| {
                    let requests = goal_inferences.clone();
                    Box::pin(async move {
                        let (reply, result) = oneshot::channel();
                        requests
                            .send(Request::GoalInference { cancel, reply })
                            .map_err(|_| aj_agent::goal::GoalError::Unsupported)?;
                        result
                            .await
                            .map_err(|_| aj_agent::goal::GoalError::Unsupported)?
                    })
                }),
            );
        }
        let session = Arc::new(ThreadRuntime::new(
            core,
            status,
            requests_tx,
            project,
            other_project,
        ));
        let driver = Driver::new(
            Arc::clone(&session),
            Arc::clone(&resources),
            Arc::clone(&self.inner.shared),
            events,
            requests,
            persistence_failure,
            goal_revision,
        );
        // The outer owner keeps the advisory lock even if the inner driver
        // panics or is aborted when the host is dropped.
        let task_registry = session.core.task_registry.clone();
        let fanout = Arc::clone(&self.inner.shared.fanout);
        let active = Arc::clone(&session);
        let mut inner = tokio::spawn(async move {
            active.core.start_watching_tasks().await;
            driver.run().await;
        });
        let driver_abort = inner.abort_handle();
        let owner_session = session_id.clone();
        let owner = Arc::clone(&session);
        let handle = tokio::spawn(async move {
            let joined = tokio::select! {
                result = &mut inner => result,
                _ = resources.stopped.cancelled() => {
                    owner.request_shutdown();
                    inner.await
                }
            };
            // A driver can leave its receive loop to drain before another
            // turn fuses the writer. Report the retained cause even then,
            // preferring it to a generic reset if the driver also panicked.
            if joined.is_err() {
                resources.journal.close();
            }
            if let Some(failure) = resources.journal.write_failure() {
                resources.fail(
                    &fanout,
                    Frame::Error {
                        session: owner_session.clone(),
                        thread: None,
                        code: PERSISTENCE_FAILED_CODE.into(),
                        message: persistence_failure_message(&failure),
                    },
                );
            }
            if let Err(err) = joined {
                if err.is_cancelled() {
                    resources.shutdown();
                } else {
                    resources.fail(
                        &fanout,
                        Frame::Reset {
                            session: owner_session.clone(),
                            thread: None,
                        },
                    );
                    tracing::warn!(
                        session = owner_session,
                        phase = "thread driver join",
                        "thread driver ended abnormally: {err}"
                    );
                }
            }
            crate::drop_background_tasks(&task_registry);
            drop(resources);
        });
        ThreadEntry {
            session,
            driver: handle,
            abort: driver_abort,
        }
    }

    /// Whether the store holds a session `id` this host could materialize.
    ///
    /// Costs one `stat`: an id that is not one this store could ever hold has
    /// already been refused by [`validate_session_id`], so nothing here builds
    /// a path out of an unchecked string.
    fn on_disk(&self, id: &str) -> Result<bool, HostError> {
        self.inner
            .cold
            .contains(id)
            .map_err(|err| HostError::Internal(Box::new(err)))
    }

    /// The session's background-task table, with wall-clock timestamps: the
    /// in-memory registry keeps `Instant`s, which mean nothing off-process.
    fn task_table(&self, session: &ThreadRuntime) -> TaskTable {
        let tasks = session
            .core
            .task_registry
            .snapshot()
            .into_iter()
            .map(|task| TaskSummary {
                id: task.id,
                owner: task.owner,
                call_id: task.call_id,
                kind: task.kind,
                label: task.label,
                status: task.status,
                started_at: wall_clock(self.inner.clock_anchor, task.started_at),
            })
            .collect();
        TaskTable { tasks }
    }

    /// Serve one session's attach block on `id`'s stream: the entries of
    /// its thread after the client's cursor, or the recent tail, read from
    /// the store.
    ///
    /// The subscriber was registered before this runs. Under the log lock
    /// this only notes the session's last position and plans the read.
    /// The read then runs off the async threads and returns nothing
    /// committed after that position. A commit after it is published as a
    /// frame, which is held behind the block. So within a connection no
    /// entry is missed and none is given twice.
    async fn serve_block(
        &self,
        subscription: fanout::Subscription,
        request: &AttachRequest,
        session: &Arc<ThreadRuntime>,
        block: &Sender<Frame>,
        stopped: &CancellationToken,
    ) -> bool {
        // The thread binding and epoch are fixed for this runtime. The log
        // lock places the read boundary before any later commit.
        let (
            read,
            draft_context,
            epoch,
            working_seen,
            turn_interrupted_seen,
            turn_outcome_seen,
            settings_seen,
            oracle_settings_seen,
            goal_seen,
            sub_agents_seen,
            task_notifications_seen,
        ) = {
            let log = tokio::select! {
                biased;
                _ = stopped.cancelled() => return false,
                log = session.core.journal.lock() => log,
            };
            // Read fresh, not off the status: the status says what the
            // driver last published, and the read below may hold a spawn
            // entry the driver has not folded yet.
            let sub_agents = session.live_subs();
            let task_notifications = session.waiting_notifications();
            let status = session.status();
            (
                log.client_read(),
                log.draft_context(),
                status.epoch.clone(),
                status.working,
                status.turn_interrupted,
                status.last_turn.map(|turn| turn.outcome),
                status.settings.clone(),
                status.oracle_settings.clone(),
                status.goal.clone(),
                sub_agents,
                task_notifications,
            )
        };
        let boundary = read.last_seq();
        // A cursor from another epoch, or one past the boundary, names no
        // position of this thread and is served a block that starts afresh:
        // the recent tail. The client learns where that starts from the
        // block and fetches what precedes it in pages (see
        // [`Self::history`]).
        let cursor = request
            .cursor
            .as_ref()
            .filter(|cursor| cursor.epoch == epoch && cursor.seq <= boundary)
            .map(|cursor| cursor.seq);
        let read = tokio::task::spawn_blocking(move || read.block(cursor)).await;
        let read = match read {
            Ok(Ok(read)) => read,
            Ok(Err(error)) => {
                return self
                    .refuse_block(
                        subscription,
                        session,
                        request.thread,
                        block,
                        stopped,
                        Box::new(error),
                    )
                    .await;
            }
            Err(error) => {
                return self
                    .refuse_block(
                        subscription,
                        session,
                        request.thread,
                        block,
                        stopped,
                        Box::new(error),
                    )
                    .await;
            }
        };
        // The warning has to describe this host's credential store: over a
        // connection that is the one inference resolves against, and the
        // client's store says nothing about whether this session can run. The
        // scripted path has no credential-backed restore context and needs no
        // warning. An auth read failure is actionable for the same reason as a
        // missing credential, so carry its exact host-side answer too.
        let main_model = Arc::clone(
            &session
                .core
                .run_config
                .lock()
                .expect("run config mutex poisoned")
                .main
                .model_info,
        );
        let credential_warning = crate::model::model_credential_warning(
            &self.inner.shared.auth,
            &main_model,
            self.inner.shared.restore.is_some(),
        )
        .await;

        if !send_block_frame(
            block,
            stopped,
            Frame::State {
                thread: session.thread(),
                session: session.id().to_string(),
                epoch: epoch.clone(),
                opens_block: true,
                working: working_seen,
                settings: settings_seen.clone(),
                oracle_settings: oracle_settings_seen.clone(),
                goal: goal_seen.clone(),
                credential_warning,
                turn_outcome: turn_outcome_seen,
                turn_interrupted: turn_interrupted_seen,
                // A sub-agent's box stays open while its turn runs, and
                // between the turns of a foreground assignment (see
                // `ThreadRuntime::live_subs`). Neither is an entry.
                sub_agents: sub_agents_seen.clone(),
                // Read from the store, so a notification that has waited
                // since before this host opened the session counts.
                task_notifications: task_notifications_seen.clone(),
                // What a session that is not stored shows of itself.
                draft_context: draft_context.clone(),
            },
        )
        .await
        {
            return false;
        }
        // The entries go out in frames of bounded size, each awaited before
        // the next is built. The capacity-one channel paces delivery when a
        // client is slow. A block that starts afresh says so in its first
        // frame, also when it has no entry.
        let aj_session::ClientBlock { start, entries, .. } = read;
        let aj_session::Entries { threads, entries } = entries;
        let mut start = start;
        let mut threads = Some(threads);
        let mut entries = entries.into_iter().peekable();
        while start.is_some() || entries.peek().is_some() {
            let frame = Frame::Entries {
                thread: session.thread(),
                session: session.id().to_string(),
                epoch: epoch.clone(),
                start: start.take(),
                entries: aj_session::Entries {
                    threads: threads.take().unwrap_or_default(),
                    entries: entries.by_ref().take(BLOCK_FRAME_ENTRIES).collect(),
                }
                .sent(),
            };
            if !send_block_frame(block, stopped, frame).await {
                return false;
            }
        }
        let oracle_run = session
            .core
            .run_config
            .lock()
            .expect("run config mutex poisoned")
            .clone();
        let oracle_enabled = !session
            .project
            .config
            .lock()
            .expect("config mutex poisoned")
            .disabled_tools
            .iter()
            .any(|tool| tool == "oracle");
        let oracle_warning = crate::oracle::warning(
            &oracle_run,
            &self.inner.shared.auth,
            self.inner.shared.restore.is_some() && oracle_enabled,
        )
        .await;
        if let Some(text) = oracle_warning
            && !send_block_frame(
                block,
                stopped,
                Frame::Event {
                    thread: session.thread(),
                    session: session.id().to_string(),
                    epoch: epoch.clone(),
                    event: aj_agent::events::AgentEvent::Warning {
                        agent_id: AgentId::Main,
                        text,
                    }
                    .into(),
                },
            )
            .await
        {
            return false;
        }
        // Neither table is an entry, so `caught_up` carries both. Taken after
        // this stream's subscriber was registered, which is why no change can
        // be missed: the registry and the queues change before the event
        // announcing it is emitted, so an event published before registration
        // is already reflected here, and one published after is held behind
        // this block and delivered after `caught_up`. One the snapshot
        // already reflects is harmless: `TaskStart` and `TaskEnd` update a
        // known task in place, and `QueueUpdate` overwrites its agent's queue.
        let tasks = self.task_table(session);
        let queues = queue_state(&session.core.journal);
        if !send_block_frame(
            block,
            stopped,
            Frame::CaughtUp {
                thread: session.thread(),
                session: session.id().to_string(),
                epoch: epoch.clone(),
                last_seq: boundary,
                tasks,
                queues,
            },
        )
        .await
        {
            return false;
        }
        self.inner
            .shared
            .fanout
            .finish_block(subscription, boundary);

        // Live state frames are lossy during backfill. Publish a fresh
        // snapshot only if the opening state changed, so other clients
        // don't see every attach as a state change.
        session.publish_state(&self.inner.shared.fanout, |status| {
            status.working != working_seen
                || status.turn_interrupted != turn_interrupted_seen
                || status.last_turn.map(|turn| turn.outcome) != turn_outcome_seen
                || status.settings != settings_seen
                || status.oracle_settings != oracle_settings_seen
                || status.goal != goal_seen
                || status.sub_agents != sub_agents_seen
                || status.task_notifications != task_notifications_seen
                || status.draft_context != draft_context
        });
        true
    }

    /// Answer an attach whose block could not be read from the store with
    /// a session-scoped error in place of the block, and take the session
    /// off the stream's attach set, as for one that could not be resolved.
    async fn refuse_block(
        &self,
        subscription: fanout::Subscription,
        session: &Arc<ThreadRuntime>,
        requested_thread: Option<aj_session::ThreadId>,
        block: &Sender<Frame>,
        stopped: &CancellationToken,
        error: aj_agent::error::BoxError,
    ) -> bool {
        let error = HostError::Internal(error);
        self.inner.shared.fanout.detach(subscription);
        let frame = Frame::Error {
            thread: requested_thread,
            session: session.id().to_string(),
            code: error.code().to_string(),
            message: error.to_string(),
        };
        send_block_frame(block, stopped, frame).await
    }
}

/// How many entries one frame of an attach block carries at most.
const BLOCK_FRAME_ENTRIES: usize = 64;

/// Sends one attach-block frame under receiver backpressure.
async fn send_block_frame(
    sender: &Sender<Frame>,
    stopped: &CancellationToken,
    frame: Frame,
) -> bool {
    tokio::select! {
        biased;
        _ = stopped.cancelled() => false,
        result = sender.send(frame) => result.is_ok(),
    }
}

/// Refuse a session id that could never name a log in this store.
///
/// The wire treats session ids as opaque strings, so one arriving from a peer
/// is checked against the store's grammar before it reaches a path or a
/// lookup. Membership in an enumeration is not a substitute: it
/// happens to be safe, but it makes path safety depend on how a lookup is
/// implemented, and it costs a directory read per question.
///
/// 404, the same answer an unknown session gets: an id that cannot name a
/// session is indistinguishable on the wire from one that names none. The
/// store refuses the same ids at its own door, which is what makes the safety
/// hold whatever route reaches it, so this gate is about *where* the refusal
/// happens rather than whether it does.
pub(crate) fn validate_session_id(session: &str) -> Result<(), HostError> {
    if aj_session::is_valid_session_id(session) {
        return Ok(());
    }
    Err(HostError::UnknownSession(session.to_string()))
}

/// Applies the same empty-prompt rule as the session driver before creation.
fn validate_prompt(content: &[UserContent]) -> Result<(), HostError> {
    if content.is_empty() {
        return Err(HostError::Invalid("the prompt is empty".to_string()));
    }
    let mut text = String::new();
    for block in content {
        let UserContent::Text(block) = block else {
            return Ok(());
        };
        text.push_str(&block.text);
    }
    if text.is_empty() {
        return Err(HostError::Invalid("the prompt is empty".to_string()));
    }
    Ok(())
}

fn resolve_model_selection(
    catalog: &[ModelInfo],
    fallback: &crate::session_setup::ModelConfig,
    selection: &ModelSelection,
) -> Result<ModelInfo, HostError> {
    validate_model_selection(selection)?;
    let mut info = catalog
        .iter()
        .find(|info| info.provider == selection.api && info.id == selection.name)
        .cloned()
        .or_else(|| {
            (fallback.model_key == (selection.api.clone(), selection.name.clone()))
                .then(|| (*fallback.model_info).clone())
        })
        .ok_or_else(|| {
            HostError::Unsupported(format!(
                "model {}/{} is not in the host catalog",
                selection.api, selection.name
            ))
        })?;
    if let Some(url) = &selection.url {
        info.base_url.clone_from(url);
    }
    Ok(info)
}

/// Apply explicit axes to a resolved baseline. A thread inherits untouched
/// axes verbatim and validates their combination. A creator may default effort
/// for its chosen model instead.
fn apply_settings(
    mut run: RunConfigSnapshot,
    settings: Option<&SessionSettings>,
    catalog: &[ModelInfo],
    auth: &AuthStorage,
    inherit_unstated: bool,
) -> Result<RunConfigSnapshot, HostError> {
    let default_settings = SessionSettings::default();
    let settings = settings.unwrap_or(&default_settings);
    apply_model_settings(&mut run.main, settings, catalog, auth, inherit_unstated)?;
    let mut oracle = settings.oracle();
    oracle.speed = settings.speed.clone();
    apply_model_settings(&mut run.oracle, &oracle, catalog, auth, inherit_unstated)?;
    run.set_speed(run.main.speed.clone());
    if let Some(selection) = &settings.account {
        run.accounts
            .set(&run.main.model_key.0, selection.name.clone());
    }
    run.bind_accounts(auth);
    Ok(run)
}

fn apply_model_settings(
    run: &mut crate::session_setup::ModelConfig,
    settings: &SessionSettings,
    catalog: &[ModelInfo],
    auth: &AuthStorage,
    inherit_unstated: bool,
) -> Result<(), HostError> {
    let speed = match settings.speed.as_deref() {
        Some(name) => speed_from_name(name).ok_or_else(|| {
            HostError::Invalid(format!(
                "invalid speed {name:?}. Expected standard, fast, ultrafast, flex, or a named mode"
            ))
        })?,
        None => run.speed.clone(),
    };

    let verbosity = run.stream_options.verbosity;
    let mut bundle_model = None;
    if let Some(selection) = &settings.model {
        let info = resolve_model_selection(catalog, run, selection)?;
        let base_bundle = run.model_key == (selection.api.clone(), selection.name.clone())
            && catalog
                .iter()
                .all(|catalog| catalog.provider != selection.api || catalog.id != selection.name);
        if base_bundle {
            if selection
                .url
                .as_deref()
                .is_some_and(|url| url != run.model_info.base_url)
            {
                return Err(HostError::Unsupported(format!(
                    "the host's injected model {}/{} cannot change its URL",
                    selection.api, selection.name
                )));
            }
        } else {
            bundle_model = Some(info);
        }
        run.model_key = (selection.api.clone(), selection.name.clone());
    }

    if inherit_unstated
        && bundle_model.is_none()
        && aj_models::speed_name(speed.as_ref()) != aj_models::speed_name(run.speed.as_ref())
    {
        bundle_model = Some((*run.model_info).clone());
    }
    if let Some(info) = bundle_model {
        let resolved = crate::model::from_model_info(auth, info, speed.clone())
            .map_err(|err| HostError::Unsupported(err.to_string()))?;
        run.provider = resolved.provider;
        run.model_info = resolved.model_info;
        run.stream_options = resolved.stream_options;
    }
    // A model choice changes only that axis. Keep the independently defaulted
    // or inherited verbosity unless this request explicitly replaces it below.
    run.stream_options.verbosity = verbosity;
    run.speed = speed.clone();
    run.stream_options.speed = speed;

    if let Some(name) = settings.thinking_display.as_deref() {
        run.thinking_display = thinking_display_from_name(name).ok_or_else(|| {
                HostError::Invalid(format!(
                    "unknown thinking display {name:?}. Expected default, summarized, detailed, or omitted"
                ))
            })?;
    }
    crate::model::apply_thinking_display(&mut run.stream_options, run.thinking_display);

    if let Some(name) = settings.verbosity.as_deref() {
        run.stream_options.verbosity = verbosity_from_name(name).ok_or_else(|| {
            HostError::Invalid(format!(
                "unknown verbosity {name:?}. Expected default, low, medium, or high"
            ))
        })?;
    }

    if let Some(name) = settings.thinking.as_deref() {
        run.thinking = thinking_config_from_name(name).ok_or_else(|| {
                HostError::Invalid(format!(
                    "unknown thinking effort {name:?}. Expected off, minimal, low, medium, high, xhigh, or max"
                ))
            })?;
        let level = run
            .thinking
            .as_ref()
            .map(thinking_level_for)
            .unwrap_or(aj_models::types::ThinkingLevel::Off);
        validate_thinking_level(&run.model_info, &level).map_err(HostError::Unsupported)?;
    } else if !inherit_unstated {
        // Unstated, so this axis is ours to default and we default it
        // against the model actually chosen. Our own
        // configured level was resolved for our own default model, and a
        // creator who names a model without naming a level would otherwise
        // inherit a level that model may have no word for.
        let configured = run
            .thinking
            .as_ref()
            .map(thinking_level_for)
            .unwrap_or(aj_models::types::ThinkingLevel::Off);
        let level = default_thinking_level(&run.model_info, &configured);
        if level != configured {
            run.thinking =
                thinking_config_from_name(level.as_str()).expect("a canonical level name parses");
        }
    }

    if inherit_unstated && settings.thinking.is_none() {
        let level = run
            .thinking
            .as_ref()
            .map(thinking_level_for)
            .unwrap_or(aj_models::types::ThinkingLevel::Off);
        validate_thinking_level(&run.model_info, &level).map_err(HostError::Unsupported)?;
    }

    Ok(())
}

fn validate_model_selection(selection: &ModelSelection) -> Result<(), HostError> {
    if selection.api.is_empty() || selection.name.is_empty() {
        return Err(HostError::Invalid(
            "model api and name must not be empty".to_string(),
        ));
    }
    if let Some(url) = selection.url.as_deref() {
        crate::model::validate_model_url(url)
            .map_err(|error| HostError::Invalid(error.to_string()))?;
    }
    Ok(())
}

/// Project one live session onto its directory entry.
fn summarize(
    session: &Arc<ThreadRuntime>,
    mut threads: Vec<aj_wire::ThreadSummary>,
) -> SessionSummary {
    let interrupted = !session.core.journal.interrupted().is_empty();
    let status = session.status();
    if let Some(id) = session.thread() {
        // The store lists threads by creation order, not UUID order.
        let index = threads
            .iter()
            .position(|thread| thread.id == id)
            .unwrap_or_else(|| {
                let index = threads.len();
                threads.push(aj_wire::ThreadSummary {
                    working_directory: None,
                    id,
                    parent: None,
                    tag: status.tag.clone(),
                    archived: false,
                    live: false,
                    working: false,
                    last_turn: None,
                    interrupted: false,
                    last_seq: None,
                    last_activity: status.last_activity,
                });
                index
            });
        let thread = &mut threads[index];
        thread.live = true;
        thread.working_directory = session
            .core
            .env
            .working_directory
            .to_str()
            .map(PathBuf::from);
        thread.working = status.session_working;
        thread.last_turn = status.last_turn;
        thread.interrupted = interrupted;
        thread.last_seq = Some(status.last_seq);
        thread.last_activity = status.branch_activity;
    }
    SessionSummary {
        other_project: session.other_project,
        id: session.id().to_string(),
        threads,
        live: true,
        working: status.session_working,
        last_seq: Some(status.last_seq),
        last_activity: status.last_activity,
        tag: status.tag.clone(),
        host: None,
        unreachable: false,
        archived: status.archived,
    }
}

/// Every agent's pending steering and follow-up messages, main first. An
/// agent with nothing queued has no entry.
fn queue_state(journal: &aj_session::Journal) -> QueueState {
    let waiting = journal.all_waiting().into_iter();
    let queues = waiting
        .filter(|(_, waiting)| waiting.input().is_some())
        .map(|(agent, waiting)| {
            let (steering, follow_up) = waiting.queued();
            AgentQueue {
                agent_id: agent,
                steering,
                follow_up,
            }
        })
        .collect();
    QueueState { queues }
}

/// Project a monotonic `Instant` onto wall clock through `anchor`, a pair of
/// clocks read at the same moment.
///
/// The anchor is read once per host rather than per call, so the same task's
/// reported start time does not move between two reads of the table. Exact
/// enough for a task table either way: the two clocks drift by microseconds
/// over a host's lifetime.
fn wall_clock(anchor: (DateTime<Utc>, Instant), at: Instant) -> DateTime<Utc> {
    let (wall, instant) = anchor;
    // Signed: a task started after the anchor is ahead of it, and
    // `saturating_duration_since` would report it as the anchor itself.
    if at >= instant {
        wall + chrono::Duration::from_std(at.duration_since(instant)).unwrap_or_default()
    } else {
        wall - chrono::Duration::from_std(instant.duration_since(at)).unwrap_or_default()
    }
}

/// Mint a fresh epoch token.
///
/// Opaque and never persisted, so a host that opens the session again
/// starts a new epoch and every cursor of the old one is refused. A client
/// is then sent a block that starts afresh, with what the open settled.
pub(crate) fn mint_epoch() -> String {
    format!("{:032x}", rand::random::<u128>())
}

/// Read the store's host id, minting and writing one when it has none.
fn resolve_host_id(sessions_dir: &Path) -> Result<String, HostError> {
    let path = sessions_dir.join(HOST_ID_FILE);
    if let Some(id) = read_host_id(&path)? {
        return Ok(id);
    }
    std::fs::create_dir_all(sessions_dir).map_err(|err| HostError::Internal(Box::new(err)))?;
    let minted = format!("{:032x}", rand::random::<u128>());
    // `create_new`, because two hosts starting in one store must not both
    // mint: the store would be advertised under two ids and a gateway would
    // see one working directory as two hosts. The loser of the race reads
    // the winner's id back.
    match std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&path)
    {
        Ok(mut file) => {
            std::io::Write::write_all(&mut file, format!("{minted}\n").as_bytes())
                .map_err(|err| HostError::Internal(Box::new(err)))?;
            Ok(minted)
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            read_host_id(&path)?.ok_or_else(|| {
                // The file exists and is blank, which only a crash between
                // the create and the write leaves behind. Overwriting it
                // would reopen the race this claim exists to close, so this
                // is the operator's call.
                HostError::Internal(
                    format!("{} is empty: remove it to mint a fresh id", path.display()).into(),
                )
            })
        }
        Err(err) => Err(HostError::Internal(Box::new(err))),
    }
}

/// The store's recorded host id, `None` when the file is absent or blank.
fn read_host_id(path: &Path) -> Result<Option<String>, HostError> {
    match std::fs::read_to_string(path) {
        Ok(id) if !id.trim().is_empty() => Ok(Some(id.trim().to_string())),
        Ok(_) => Ok(None),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(HostError::Internal(Box::new(err))),
    }
}

/// Release thread runtimes independently after an idle, unattached grace.
/// Epochs keep observations from one incarnation out of a reopened runtime.
///
/// Two clocks have to agree before a session goes, because neither sees the
/// whole picture. This task's own observation covers what the session cannot
/// report, its last client detaching, but it only samples on a tick, so work
/// that starts and ends between two ticks is invisible to it. The session's own
/// `last_work` covers exactly that, but it does not move when a client comes or
/// goes. A session is due when both say a full grace has passed.
///
/// Holds a weak reference, so a host whose last handle is gone lets this task
/// exit rather than keeping its sessions alive.
fn spawn_idle_sweeper(inner: &Arc<HostInner>) {
    let weak = Arc::downgrade(inner);
    let grace = inner.idle_grace;
    // Half the grace, so a session goes at most one tick later than its grace
    // is up. Floored because a test's grace can be tiny.
    let tick = (grace / 2).max(Duration::from_millis(1));
    tokio::spawn(async move {
        let mut idle_since: HashMap<(String, String), Instant> = HashMap::new();
        loop {
            tokio::time::sleep(tick).await;
            let Some(inner) = weak.upgrade() else { return };
            let host = SessionHost { inner };
            if host.alive().is_err() {
                return;
            }
            let held: Vec<_> = host
                .inner
                .sessions
                .slots()
                .values()
                .filter_map(|s| s.live.as_ref())
                .flat_map(LiveEntry::snapshot)
                .collect();
            let fanout = &host.inner.shared.fanout;
            let now = Instant::now();

            for session in &held {
                let key = (session.id().to_owned(), session.status().epoch.clone());
                // A session whose driver ended on its own (a fused log) has
                // nothing to wait a grace for: `release_if_idle` reaps it.
                if session.driver_gone() {
                    idle_since.remove(&key);
                    let worked = session.status().last_work;
                    host.release_if_idle(session, worked);
                    continue;
                }
                if !live::releasable(session, fanout) {
                    idle_since.remove(&key);
                    continue;
                }
                let observed = *idle_since.entry(key.clone()).or_insert(now);
                let worked = session.status().last_work;
                if now.duration_since(observed) >= grace && now.duration_since(worked) >= grace {
                    idle_since.remove(&key);
                    host.release_if_idle(session, worked);
                }
            }
            // Drop what we remember about sessions this host no longer holds,
            // so the map tracks the live set rather than its history.
            idle_since.retain(|(id, epoch), _| {
                held.iter()
                    .any(|session| session.id() == id && session.status().epoch == *epoch)
            });
        }
    });
}

/// Batch background directory updates, but publish user changes promptly.
///
/// Holds a weak reference so a host whose last handle is gone lets this
/// task exit rather than keeping the session map alive.
fn spawn_list_publisher(inner: &Arc<HostInner>) {
    let weak = Arc::downgrade(inner);
    let fanout = Arc::clone(&inner.shared.fanout);
    let coalesce = inner.list_coalesce;
    tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = fanout.list_immediate().notified() => {}
                _ = fanout.list_dirty().notified() => {
                    // A user action also interrupts a window already opened
                    // by background activity. One publisher keeps snapshots
                    // ordered regardless of which kind of change woke it.
                    tokio::select! {
                        biased;
                        _ = fanout.list_immediate().notified() => {}
                        _ = tokio::time::sleep(coalesce) => {}
                    }
                }
            }
            let Some(inner) = weak.upgrade() else { return };
            let host = SessionHost { inner };
            // A shut-down host has drained its session map, so a directory
            // composed from it would report every torn-down session from its
            // cold row, dropping its position and walking its stamp backwards
            // on the last frame a client ever sees. Nothing will mark the
            // directory dirty again either.
            if host.alive().is_err() {
                return;
            }
            host.inner.list_builds.fetch_add(1, Ordering::Relaxed);
            fanout.publish_list(host.directory().sessions);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_host(dir: &std::path::Path) -> SessionHost {
        host_in(dir, ProjectSessions::new(dir.join("sessions")))
    }

    fn host_in(dir: &Path, persistence: ProjectSessions) -> SessionHost {
        let config = crate::test_support::harness_config(dir);
        SessionHost::new(HostSetup {
            config: Arc::new(StdMutex::new(config.clone())),
            layers: Arc::new(StdMutex::new(crate::settings::ConfigLayers {
                user: config,
                project: Default::default(),
                project_path: None,
                writes: Default::default(),
            })),
            catalog: Arc::new(Vec::new()),
            defaults: RunConfigDefaults::fixed(
                crate::test_support::scripted_run_config(vec![
                    crate::test_support::finalized_text_message("ready"),
                ])
                .lock()
                .unwrap()
                .clone(),
            ),
            restore: None,
            persistence,
            auth: AuthStorage::new(dir.join("auth.json")),
            working_directory: dir.to_owned(),
            name: None,
            idle_grace: None,
            live_capacity: None,
            list_coalesce: None,
        })
        .unwrap()
    }

    #[tokio::test]
    async fn project_ownership_survives_access_from_another_launch_directory() {
        let root = tempfile::tempdir().unwrap();
        let project = |name: &str| {
            let cwd = root.path().join(name);
            std::fs::create_dir_all(cwd.join(".git")).unwrap();
            std::fs::create_dir(cwd.join(".aj")).unwrap();
            let store = ProjectSessions::for_project(
                root.path().join("sessions.sqlite3"),
                root.path().join("sessions").join(name),
                name.into(),
            )
            .with_working_directory(cwd.clone());
            (cwd, store)
        };
        let (a, store_a) = project("a");
        let (b, store_b) = project("b");
        std::fs::write(b.join(".aj/config.toml"), "compact_keep_recent = 2317\n").unwrap();
        let mut log = SessionLog::create(&store_b).unwrap();
        let id = log.session_id().to_owned();
        let point = log
            .append(AgentId::Main, message("remote project"))
            .unwrap();
        let thread = log.current_branch_id().unwrap();
        let fork = log
            .fork_branch(&point.id, vec![message("fork")], None)
            .unwrap();
        drop(log);
        let host = host_in(&a, store_a.clone());
        let sibling = host_in(&b, store_b.clone());
        assert_eq!(host.hello().host_id, sibling.hello().host_id);
        let rows = host.sessions().await.unwrap().sessions;
        assert!(
            rows.iter()
                .any(|row| row.id == id && row.other_project && !row.live)
        );
        assert!(store_a.get_latest_session_id().unwrap().is_none());
        assert!(matches!(
            host.config(&id, None).await,
            Err(HostError::Invalid(_))
        ));
        assert!(
            host.config(&id, Some(thread))
                .await
                .unwrap()
                .project_keys
                .contains(&"compact_keep_recent".to_owned())
        );
        host.edit_config(
            &id,
            Some(fork),
            aj_wire::ConfigEdit {
                key: "compact_keep_recent".into(),
                value: Some("2399".into()),
                persist: PersistAction::ProjectSet,
            },
        )
        .await
        .unwrap();
        assert!(
            std::fs::read_to_string(b.join(".aj/config.toml"))
                .unwrap()
                .contains("2399")
        );
        assert!(!a.join(".aj/config.toml").exists());
        assert!(!SessionLock::is_held(&store_b, &id).unwrap());
        let runtime = host.live(&id).await.unwrap();
        assert_eq!(runtime.core.env.working_directory, b);
        assert_eq!(
            runtime.project.config.lock().unwrap().compact_keep_recent,
            2399
        );
        assert_eq!(runtime.thread(), Some(thread));
        assert!(SessionLock::is_held(&store_b, &id).unwrap());
        assert!(!SessionLock::is_held(&store_a, &id).unwrap());
        assert!(matches!(
            sibling.live(&id).await,
            Err(HostError::Locked { .. })
        ));
        let fresh = host.create().await.unwrap();
        assert_eq!(
            host.live(&fresh).await.unwrap().core.env.working_directory,
            a
        );
        host.shutdown().await;
        assert_eq!(
            sibling.live(&id).await.unwrap().core.env.working_directory,
            b
        );
        sibling.shutdown().await;
    }

    #[tokio::test]
    async fn an_open_waiting_on_draft_commit_reuses_its_runtime() {
        let dir = tempfile::tempdir().unwrap();
        let host = test_host(dir.path());
        let id = host.create().await.unwrap();
        let original = host.live(&id).await.unwrap();
        let mut log = original.core.journal.lock().await;
        let permit = host.reserve(&id).await.unwrap();
        assert!(original.thread().is_none());
        log.record(|log| log.append(AgentId::Main, message("first durable action")))
            .unwrap();
        // The commit has made its UUID visible, but materialization must
        // still wait for the writer before rechecking the draft's binding.
        let address = aj_wire::ThreadAddress {
            session: id.clone(),
            thread: log.id().unwrap(),
        };
        let mut opening = Box::pin(host.materialize_branch(&permit, &address, None));
        let polled = std::future::poll_fn(|cx| {
            std::task::Poll::Ready(std::future::Future::poll(opening.as_mut(), cx))
        })
        .await;
        assert!(polled.is_pending());
        drop(log);
        let opened = opening.await.unwrap();
        assert!(
            Arc::ptr_eq(&original, &opened),
            "a draft gaining its address is still the same runtime"
        );
        assert_eq!(host.inner.sessions.runtimes(&id).len(), 1);
        drop(permit);
        host.shutdown().await;
    }

    fn message(text: &str) -> aj_session::LogEntryKind {
        aj_session::LogEntryKind::Message {
            message: aj_agent::message::AgentMessage::wire(aj_models::types::Message::User(
                aj_models::types::UserMessage {
                    content: vec![UserContent::text(text)],
                    timestamp: 0,
                },
            )),
        }
    }

    #[tokio::test]
    async fn deletion_fences_the_writer_and_invalidates_attached_views_only_on_commit() {
        let dir = tempfile::tempdir().unwrap();
        let host = test_host(dir.path());
        let session = host.create().await.unwrap();
        let runtime = host.live(&session).await.unwrap();
        let journal = &runtime.core.journal;
        journal
            .record(|log| log.append(AgentId::Main, message("source")))
            .await
            .unwrap();
        let original = journal.id().unwrap();
        let stale = host.delete(&session, Some(original), None).await.unwrap();
        assert!(stale.session_deleted);
        let point = journal.lock().await.head().cloned().unwrap();
        let fork = journal
            .fork_branch(&point, vec![message("fork")], None)
            .await
            .unwrap();
        let mut attached = host
            .attach_with(
                &[AttachRequest {
                    session: session.clone(),
                    thread: Some(original),
                    cursor: None,
                }],
                ListFrames::Omitted,
            )
            .await
            .unwrap();
        while !matches!(attached.recv().await.unwrap(), Frame::CaughtUp { .. }) {}
        assert!(matches!(
            host.delete(&session, Some(original), Some(&stale)).await,
            Err(HostError::Conflict { .. })
        ));
        assert!(!journal.is_closed());
        assert!(host.inner.shared.fanout.attached(&session));
        let plan = host.delete(&session, Some(original), None).await.unwrap();
        assert!(!plan.session_deleted);
        host.delete(&session, Some(original), Some(&plan))
            .await
            .unwrap();
        assert!(journal.is_closed());
        assert!(fork.is_closed());
        while !matches!(attached.recv().await.unwrap(), Frame::Reset { .. }) {}
        assert!(!host.inner.shared.fanout.attached(&session));
        assert!(matches!(
            host.open_target(&session, Some(original)).await,
            Err(HostError::UnknownThread(_))
        ));
        assert_eq!(host.open_target(&session, None).await.unwrap(), fork.id());

        // Deleting a cold session must respect the same advisory lock as opening it.
        let rival = host.claim(&session).unwrap();
        assert!(matches!(
            host.delete(&session, None, None).await,
            Err(HostError::Locked { .. })
        ));
        drop(rival);
        let plan = host.delete(&session, None, None).await.unwrap();
        host.delete(&session, None, Some(&plan)).await.unwrap();
        assert!(host.sessions().await.unwrap().sessions.is_empty());
        host.shutdown().await;
    }

    #[tokio::test]
    async fn deletion_refuses_live_background_work_without_cancelling_it() {
        use aj_agent::tool::{TaskKind, TaskOutputSource, TaskRead};
        struct Output;
        impl TaskOutputSource for Output {
            fn snapshot(&self) -> TaskRead {
                TaskRead::default()
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let host = test_host(dir.path());
        let session = host.create().await.unwrap();
        let runtime = host.live(&session).await.unwrap();
        runtime
            .core
            .journal
            .record(|log| log.append(AgentId::Main, message("source")))
            .await
            .unwrap();
        let plan = host.delete(&session, None, None).await.unwrap();
        let (_, cancel) = runtime.core.task_registry.register_unowned_for_test(
            AgentId::Main,
            "test".into(),
            TaskKind::Bash {
                command: "true".into(),
            },
            "task".into(),
            Arc::new(Output),
        );
        assert!(
            matches!(host.delete(&session, None, Some(&plan)).await, Err(HostError::Conflict { reason }) if reason.contains("background tasks"))
        );
        assert!(!cancel.is_cancelled());
        assert!(!runtime.core.journal.is_closed());
        host.shutdown().await;
    }

    #[tokio::test]
    async fn abandoning_an_open_does_not_abandon_thread_construction() {
        let dir = tempfile::tempdir().unwrap();
        let host = test_host(dir.path());
        let session = host.create().await.unwrap();
        let original = host.live(&session).await.unwrap();
        let journal = &original.core.journal;
        journal
            .record(|log| log.append(AgentId::Main, message("source")))
            .await
            .unwrap();
        let point = journal.lock().await.head().cloned().unwrap();
        let fork = journal
            .fork_branch(&point, vec![message("fork")], None)
            .await
            .unwrap();
        let address = aj_wire::ThreadAddress {
            session,
            thread: fork.id().unwrap(),
        };
        let other_id = host.create().await.unwrap();
        let other = host.live(&other_id).await.unwrap();
        other
            .core
            .journal
            .record(|log| log.append(AgentId::Main, message("other")))
            .await
            .unwrap();
        let other_address = aj_wire::ThreadAddress {
            session: other_id,
            thread: other.thread().unwrap(),
        };
        // Hold the log across cancellation so construction cannot yet finish.
        let log = journal.lock().await;
        let mut open = Box::pin(host.thread_local_handles(&address));
        let polled = std::future::poll_fn(|cx| {
            std::task::Poll::Ready(std::future::Future::poll(open.as_mut(), cx))
        })
        .await;
        assert!(polled.is_pending());

        drop(open);
        // No scheduling assumption: the first open already transferred the
        // reservation. A second opener has to wait but B remains responsive.
        let mut second = Box::pin(host.thread_local_handles(&address));
        tokio::select! {
            biased;
            _ = &mut second => panic!("second open passed blocked recovery"),
            _ = tokio::task::yield_now()=>{}
        }
        let unrelated = async {
            host.thread_command(
                &other_address,
                Command::Cancel {
                    agent: AgentId::Main,
                },
            )
            .await
            .unwrap();
            host.thread_local_handles(&other_address).await.unwrap();
            assert_eq!(host.directory().sessions.len(), 2);
        };
        tokio::time::timeout(Duration::from_secs(5), unrelated)
            .await
            .expect("unrelated session blocked behind recovery");
        drop(second);
        drop(log);
        // Wait for installation without opening a runtime ourselves.
        drop(host.reserve(&address.session).await.unwrap());
        let list = host.directory();
        assert!(
            list.sessions
                .iter()
                .flat_map(|row| &row.threads)
                .any(|thread| thread.id == address.thread && thread.live)
        );
        host.shutdown().await;
    }

    #[tokio::test]
    async fn waiting_opens_share_one_owner_after_the_previous_slot_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let host = test_host(dir.path());
        let id = host.create().await.unwrap();
        host.command(
            &id,
            Command::Prompt {
                agent: AgentId::Main,
                content: vec![UserContent::text("seed")],
            },
        )
        .await
        .unwrap();
        host.shutdown().await;

        let host = test_host(dir.path());
        // Both cold opens queue before an unsuccessful opener gives up
        // its empty reservation. Neither can install through that old slot.
        let previous = host.reserve(&id).await.unwrap();
        let mut opens =
            Box::pin(async { tokio::join!(host.local_handles(&id), host.local_handles(&id)) });
        tokio::select! {
            biased;
            _ = &mut opens => panic!("opens passed the existing reservation"),
            _ = tokio::task::yield_now()=>{}
        }
        drop(previous);
        let (first, second) = opens.await;
        assert!(Arc::ptr_eq(&first.unwrap().agent, &second.unwrap().agent));
        host.shutdown().await;
    }

    #[tokio::test]
    async fn a_cancelled_open_releases_its_pending_subscription() {
        let dir = tempfile::tempdir().unwrap();
        let host = test_host(dir.path());
        let id = host.create().await.unwrap();
        let sessions = host.reserve(&id).await.unwrap();
        let requests = [AttachRequest {
            session: id.clone(),
            thread: None,
            cursor: None,
        }];
        let mut opening = Box::pin(host.attach_with(&requests, ListFrames::Omitted));
        let polled = std::future::poll_fn(|cx| {
            std::task::Poll::Ready(std::future::Future::poll(opening.as_mut(), cx))
        })
        .await;
        assert!(polled.is_pending());
        assert!(host.inner.shared.fanout.attached(&id));
        drop(opening);
        assert!(!host.inner.shared.fanout.attached(&id));
        drop(sessions);
        host.shutdown().await;
    }

    #[tokio::test]
    async fn a_draft_committing_during_backfill_keeps_live_delivery() {
        let dir = tempfile::tempdir().unwrap();
        let host = test_host(dir.path());
        let id = host.create().await.unwrap();
        let mut stream = host
            .attach_with(
                &[AttachRequest {
                    session: id.clone(),
                    thread: None,
                    cursor: None,
                }],
                ListFrames::Omitted,
            )
            .await
            .unwrap();
        assert!(matches!(
            stream.recv().await,
            Some(Frame::State {
                opens_block: true,
                thread: None,
                ..
            })
        ));
        // The capacity-one block channel cannot finish: its empty Entries
        // frame still precedes CaughtUp. Commit the first prompt meanwhile.
        host.command(
            &id,
            Command::Prompt {
                agent: AgentId::Main,
                content: vec![UserContent::text("first prompt")],
            },
        )
        .await
        .unwrap();
        let thread = host.open_target(&id, None).await.unwrap().unwrap();
        let outcome = tokio::time::timeout(Duration::from_secs(5), async {
            let mut caught_up = false;
            let mut saved_reply = false;
            let mut idle = false;
            while !(saved_reply && idle) {
                match stream.recv().await.expect("stream stays open") {
                    Frame::CaughtUp { .. } => caught_up = true,
                    Frame::Entries { entries, .. } if caught_up => {
                        saved_reply |= serde_json::to_string(&entries).unwrap().contains("ready");
                    }
                    Frame::State {
                        thread: Some(bound),
                        working: false,
                        turn_outcome: Some(_),
                        opens_block: false,
                        ..
                    } if caught_up => {
                        assert_eq!(bound, thread);
                        idle = true;
                    }
                    _ => {}
                }
            }
        })
        .await;
        host.shutdown().await;
        outcome.expect("durable reply and live completion both arrive after promotion");
    }

    #[tokio::test]
    async fn a_refused_explicit_branch_block_releases_its_attachment() {
        let dir = tempfile::tempdir().unwrap();
        let host = test_host(dir.path());
        let id = host.create().await.unwrap();
        host.command(
            &id,
            Command::Tag {
                tag: Some("saved".into()),
            },
        )
        .await
        .unwrap();
        let live = host.live(&id).await.unwrap();
        host.command(
            &id,
            Command::Prompt {
                agent: AgentId::Main,
                content: vec![UserContent::text("source prompt")],
            },
        )
        .await
        .unwrap();
        let thread = live.thread().unwrap();
        let (subscriber, subscriptions, _frames, stopped) = host
            .inner
            .shared
            .fanout
            .register_targets(&[(id.clone(), Some(thread))], ListFrames::Omitted);
        assert_eq!(
            host.inner.shared.fanout.bind_runtime(
                subscriptions[0],
                &live.status().epoch,
                live.thread()
            ),
            fanout::BindOutcome::Bound
        );
        let (block, mut received) = tokio::sync::mpsc::channel(1);
        assert!(
            host.refuse_block(
                subscriptions[0],
                &live,
                Some(thread),
                &block,
                &stopped,
                std::io::Error::other("block read failed").into()
            )
            .await
        );
        assert!(
            matches!(received.recv().await.unwrap(), Frame::Error { thread: Some(id), .. } if id == thread)
        );
        assert!(
            !host.inner.shared.fanout.attached(&id),
            "a refused thread must not retain the shared session lock"
        );
        host.inner.shared.fanout.deregister(subscriber);
        host.shutdown().await;
    }

    /// Credential presentation reads the host's store, and a runtime key
    /// changes its answer. A scripted host opts out rather than warning about
    /// a provider that intentionally authenticates nowhere.
    #[tokio::test]
    async fn the_credential_warning_describes_the_hosts_store() {
        let dir = tempfile::tempdir().expect("tempdir");
        let auth = AuthStorage::new(dir.path().join("auth.json"));
        let warning = crate::model::credential_warning(&auth, "anthropic", true)
            .await
            .expect("an empty host store warns");
        assert!(warning.contains("no credentials for provider \"anthropic\""));

        auth.set_runtime_api_key("anthropic", "host-key".into())
            .await;
        assert_eq!(
            crate::model::credential_warning(&auth, "anthropic", true).await,
            None
        );
        assert_eq!(
            crate::model::credential_warning(&auth, "scripted", false).await,
            None
        );
    }

    /// The name a host falls back to is its whole working directory, written
    /// the way a person writes it. Not its last segments: how deep two clones
    /// differ is not something a host can know.
    #[test]
    fn a_derived_name_is_the_working_directory_under_a_tilde() {
        let home = Path::new("/home/umber");
        assert_eq!(
            derive_host_name(Path::new("/home/umber/work/umber/aj"), Some(home)).as_deref(),
            Some("~/work/umber/aj"),
        );
        assert_eq!(
            derive_host_name(home, Some(home)).as_deref(),
            Some("~"),
            "a host serving home itself is named for it, with nothing trailing",
        );
    }

    /// Only a directory under home is abbreviated, and the abbreviation needs
    /// a home to measure against.
    #[test]
    fn a_directory_outside_home_keeps_its_absolute_path() {
        let outside = Path::new("/srv/build/aj");
        assert_eq!(
            derive_host_name(outside, Some(Path::new("/home/umber"))).as_deref(),
            Some("/srv/build/aj"),
        );
        assert_eq!(
            derive_host_name(outside, None).as_deref(),
            Some("/srv/build/aj"),
            "with no home there is nothing to abbreviate against",
        );
    }

    /// Over the cap the head goes: a path is told from another by its tail.
    /// Whole segments where one fits, so what is left still reads as a path.
    #[test]
    fn an_overlong_path_keeps_its_tail() {
        let home = Path::new("/home/u");
        let long_segment = "a".repeat(76);
        let deep = home.join(&long_segment).join("aj");
        assert_eq!(
            derive_host_name(&deep, Some(home)).as_deref(),
            Some(format!("{long_segment}/aj").as_str()),
            "the `~/` head goes and the segment under it survives whole",
        );

        let one_segment = format!("/{}", "b".repeat(100));
        assert_eq!(
            derive_host_name(Path::new(&one_segment), None).as_deref(),
            Some("b".repeat(MAX_HOST_NAME_BYTES).as_str()),
            "a segment that does not fit is cut, because there is nothing else to keep",
        );
    }

    /// A segment is dropped because it was severed, not because it is at the
    /// front. When the cut lands exactly on a separator the whole window is
    /// already whole segments, and dropping the first would throw away the
    /// part that tells this host from its neighbour.
    #[test]
    fn a_tail_that_starts_on_a_separator_keeps_every_segment_it_has() {
        let head = "a".repeat(10);
        let tail = "b".repeat(69);
        let path = format!("/{head}/{tail}");
        assert_eq!(path.len(), MAX_HOST_NAME_BYTES + 1, "one byte over the cap");

        assert_eq!(
            derive_host_name(Path::new(&path), None).as_deref(),
            Some(format!("{head}/{tail}").as_str()),
            "only the leading separator went",
        );
    }

    /// Dropping the severed segment must leave a name behind. A path whose
    /// only separator inside the cap is its last byte has nothing after it.
    #[test]
    fn a_trailing_separator_does_not_swallow_the_whole_name() {
        let path = format!("/{}/", "a".repeat(90));
        let name = derive_host_name(Path::new(&path), None).expect("a legal name");
        assert!(name.len() <= MAX_HOST_NAME_BYTES, "{name:?} fits the cap");
        assert!(path.ends_with(&name), "{name:?} is the tail of {path:?}");
    }

    /// The cut lands on a character boundary rather than inside a character,
    /// so a path of multi-byte segments yields a name and not a panic.
    #[test]
    fn an_overlong_path_of_wide_characters_is_cut_between_characters() {
        let wide = format!("/{}", "€".repeat(40));
        assert!(
            !wide.is_char_boundary(wide.len() - MAX_HOST_NAME_BYTES),
            "the naive cut would split a character"
        );

        let name = derive_host_name(Path::new(&wide), None).expect("a legal name");
        assert!(name.len() <= MAX_HOST_NAME_BYTES, "{name:?} fits the cap");
        assert!(wide.ends_with(&name), "{name:?} is the tail of {wide:?}");
        assert!(
            name.chars().all(|char| char == '€'),
            "whole characters only: {name:?}"
        );
    }

    /// A working directory that makes no legal name leaves the host labelled
    /// by its id, which is what a client did with every host before names.
    #[test]
    fn a_path_that_makes_no_legal_name_yields_none() {
        assert_eq!(derive_host_name(Path::new("/srv/two\nlines"), None), None);
        assert_eq!(derive_host_name(Path::new(""), None), None);
    }
}

fn internal(error: impl std::error::Error + Send + Sync + 'static) -> HostError {
    HostError::Internal(Box::new(error))
}
