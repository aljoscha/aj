//! Remote-control protocol data types.
//!
//! This crate contains only serializable models and the rules a field's value
//! has to satisfy ([`normalize_host_name`]). Transport and session behavior
//! live in their respective frontend and application crates.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use aj_agent::events::{AgentEvent, AgentId, AgentSettings};
use aj_agent::message::AgentMessage;
use aj_agent::tool::{TaskId, TaskKind, TaskStatus};
use aj_models::streaming::AssistantMessageEvent;
use aj_models::types::{ImageContent, Message, TextContent, UserContent};
use chrono::{DateTime, Utc};
use serde::de::{DeserializeOwned, Error as _, IgnoredAny, MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::value::RawValue;

mod credentials;
pub use credentials::*;

mod threads;
pub use threads::{
    FinishedTurn, ForkPoint, ForkRequest, ForkStart, ThreadAddress, ThreadCreated, ThreadSummary,
};

mod session_preview;
pub use session_preview::{SessionPreview, SessionPreviews};

mod provider_usage;
pub use provider_usage::{
    ProviderUsageReport, ProviderUsageStatus, UsageOutcome, UsageResetFailure, UsageResetRequest,
    UsageResetResponse,
};

mod session_info;
pub use session_info::{SessionInfo, UsageBucket};

mod prompt_history;
pub use prompt_history::{HistoryPrompt, PROMPT_HISTORY_LIMIT, PromptHistory};

// The envelope committed entries travel in has one definition, which the
// session store shares. An entry is carried as the JSON its host's store
// holds: this crate does not interpret it, and a gateway forwards it as it
// came.
pub use aj_session_format::{
    Entries, Page, PlacedEntry, SentEntry, ThreadId, ThreadInfo, ViewStart,
};

/// Generation 8 clients would treat a foreign row as eligible for
/// unnamed continuation, potentially sending a prompt to the wrong project.
pub const PROTOCOL_VERSION: u32 = 9;

/// Host-rendered full-session HTML, saved by the requesting client.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionExport {
    pub html: String,
}

/// One page of one agent's earlier history in a session, as entries.
///
/// `GET /v1/sessions/{id}/history?before=N&limit=M[&agent=K]` answers the
/// main agent's entries before position `before`, or sub-agent `K`'s,
/// starting at one of that agent's messages at least `limit` entries back.
/// A client puts what the page shows in front of that
/// agent's transcript and asks again with `before = start` until `start`
/// is `1`.
#[derive(Clone, Debug, Serialize)]
pub struct HistoryPage {
    /// The session epoch the positions belong to. A client drops a page
    /// whose epoch is not the one it is attached under.
    pub epoch: String,
    #[serde(flatten)]
    pub page: Page<SentEntry>,
}

/// Read by its fields, because an entry keeps the text it came as and
/// serde cannot hand that over through a flattened field.
impl<'de> Deserialize<'de> for HistoryPage {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct Fields {
            epoch: String,
            agent: AgentId,
            start: u64,
            end: u64,
            #[serde(default)]
            usage: Option<aj_models::types::Usage>,
            #[serde(default)]
            sub_usage: std::collections::BTreeMap<usize, aj_models::types::Usage>,
            #[serde(default)]
            threads: Vec<ThreadInfo>,
            entries: Vec<PlacedEntry<SentEntry>>,
        }
        let fields = Fields::deserialize(deserializer)?;
        Ok(Self {
            epoch: fields.epoch,
            page: Page {
                agent: fields.agent,
                start: fields.start,
                end: fields.end,
                usage: fields.usage,
                sub_usage: fields.sub_usage,
                entries: Entries {
                    threads: fields.threads,
                    entries: fields.entries,
                },
            },
        })
    }
}

/// The sub-agents a host runs, as every `state` frame says them. Neither
/// set is in the entries. A client reads which sub-agents run from the
/// latest frame, and needs both sets to tell a run that goes on from one
/// that ended without a record.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveSubAgents {
    /// Those with a turn in flight.
    #[serde(default)]
    pub running: Vec<usize>,
    /// Those with a foreground assignment that is not finished, running
    /// or between turns.
    #[serde(default)]
    pub assigned: Vec<usize>,
}

/// How many task notifications wait for one agent of a session: tasks that
/// ended and that the agent has not been told of yet.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitingNotifications {
    pub agent_id: AgentId,
    pub count: usize,
}

/// One host a fan-out read could not include, named for the user.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostFailure {
    pub host: String,
    pub message: String,
}

/// A creator-selected model, resolved against the receiving host's catalog.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelSelection {
    pub api: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    pub name: String,
}

/// An account choice for the session's initial provider.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountSelection {
    /// None resets to Provider default. An empty string pins the unnamed account,
    /// and any other string pins that exact label in the host's auth store.
    pub name: Option<String>,
}

/// Optional creator overrides for a session.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelSelection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oracle_model: Option<ModelSelection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oracle_thinking: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oracle_verbosity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_display: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verbosity: Option<String>,
    /// Creation-only account choice. Absence leaves the choice unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<AccountSelection>,
}

impl SessionSettings {
    /// Project only Oracle inference overrides onto the ordinary settings axes.
    pub fn oracle(&self) -> Self {
        Self {
            model: self.oracle_model.clone(),
            thinking: self.oracle_thinking.clone(),
            verbosity: self.oracle_verbosity.clone(),
            ..Default::default()
        }
    }
}

/// A prompt represented either as plain text or typed content blocks.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PromptInput {
    Text { text: String },
    Content { content: Vec<UserContent> },
}

impl PromptInput {
    /// Converts the wire input into the content accepted by the session host.
    pub fn into_content(self) -> Vec<UserContent> {
        match self {
            Self::Text { text } => vec![UserContent::text(text)],
            Self::Content { content } => content,
        }
    }
}

/// Creates a session with optional creator settings and first prompt.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CreateSessionRequest {
    /// Which host the session is created on, named in the same vocabulary
    /// [`SessionSummary::host`] and [`HostSummary::id`] use.
    ///
    /// A gateway needs it unless exactly one host is enrolled, and refuses an
    /// ambiguous create rather than guessing. A plain host accepts its own id
    /// and nothing else, because it serves one working directory. Absent
    /// leaves the choice to the server that answers, which is what keeps a
    /// client that never names a host working.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<SessionSettings>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<PromptInput>,
    /// The original Main thread's initial name. Same rules as [`TagRequest`],
    /// so a blank one leaves the thread unnamed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    /// The initial environment overlay for this session, independent of host
    /// defaults. An explicitly empty map remains distinct from absence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<BTreeMap<String, String>>,
}

/// Identifies a newly created session, and says what the create could not
/// apply to it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCreated {
    pub id: String,
    /// What the create asked for after minting the session and could not do,
    /// in the host's own words, absent when it applied everything.
    ///
    /// The session exists whenever this is present, which is why a create
    /// that could not label its session still answers 200 with an id: the
    /// client shows this and retags rather than creating a second session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incomplete: Option<String>,
}

/// Submits a prompt to an optional viewed agent.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PromptRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentId>,
    #[serde(flatten)]
    pub input: PromptInput,
}

/// Queues steering text for an optional viewed agent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SteerRequest {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentId>,
}

/// Cancels an optional viewed agent.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CancelRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentId>,
}

/// Explicitly terminates a sub-agent assignment, including an interrupted one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KillAgentRequest {
    pub agent: AgentId,
}

/// A pending-message queue mutation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueOperation {
    Remove,
    Clear,
}

/// Withdraws one agent's pending message or clears all session queues.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueRequest {
    pub op: QueueOperation,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentId>,
}

pub use aj_agent::goal::GoalRequest;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GoalOutcome {
    pub goal: Option<aj_agent::goal::Goal>,
}

/// The text withdrawn by a queue mutation, when one was pending.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueOutcome {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

/// What an accepted mutation says to the client that issued it. An empty
/// HTTP body also means complete acceptance with nothing to say. Effects
/// still arrive on the event stream.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CommandAcceptance {
    /// A partial-success diagnostic.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incomplete: Option<String>,
    /// The confirmation of a change that stored no entry: one made on a
    /// draft, or one the session does not record. No client is given an
    /// entry to show it from, so the issuing client shows this, as a
    /// notice of its own. Absent when the change stored an entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmation: Option<String>,
}

/// Starts a manual compaction with optional instructions.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompactRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
}

/// The host's config as the settings editor shows it: schema-keyed values of
/// the user layer and the effective merge, which project keys are set, and
/// the catalogs the editor offers. Never credentials.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HostConfig {
    pub user: BTreeMap<String, String>,
    pub effective: BTreeMap<String, String>,
    pub project_keys: Vec<String>,
    pub has_project: bool,
    pub models: Vec<aj_models::registry::ModelInfo>,
    pub tools: Vec<String>,
    pub skills: Vec<String>,
}

/// One host config value to write into the layer `persist` names. `value` is
/// absent only for a project clear.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigEdit {
    pub key: String,
    pub value: Option<String>,
    pub persist: PersistAction,
}

/// Discovered metadata only, never a skill's body.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SkillInfo {
    pub name: String,
    pub description: String,
    pub path: String,
    pub enabled: bool,
    pub disable_model_invocation: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillToggle {
    pub name: String,
    pub disable: bool,
}

/// Which host config layer a change is also written to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PersistAction {
    /// The session only, no config file changes.
    #[default]
    None,
    /// The host's user config.
    User,
    /// An override in the host's project config.
    ProjectSet,
    /// Remove the override from the host's project config.
    ProjectClear,
}

impl PersistAction {
    fn is_none(&self) -> bool {
        *self == Self::None
    }
}

/// Applies an inference setting change. Account mutations use [`AccountRequest`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingsRequest {
    #[serde(default, skip_serializing_if = "PersistAction::is_none")]
    pub persist: PersistAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentId>,
    #[serde(flatten)]
    pub change: SessionSettings,
}

/// Selects a provider-local account for one session, without changing auth defaults.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountRequest {
    pub provider: String,
    /// Null or absence resets to Provider default. Empty pins the unnamed account.
    pub account: Option<String>,
}

/// Non-secret account choices and selection state from the host's auth store.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountList {
    pub provider: String,
    /// The session pin, or None for Provider default.
    pub selected: Option<String>,
    /// The provider's default account label, if one exists.
    pub default: Option<String>,
    /// Exact labels, including the empty string for an unnamed account.
    pub accounts: Vec<String>,
    pub override_active: bool,
    /// Human-readable credential source, never a credential value.
    pub source: String,
}

/// Thread-scoped changes applied to the inherited state of a fork target.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThreadChanges {
    #[serde(default, skip_serializing_if = "session_settings_empty")]
    pub settings: SessionSettings,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub accounts: BTreeMap<String, Option<String>>,
}

impl ThreadChanges {
    pub fn is_empty(&self) -> bool {
        session_settings_empty(&self.settings) && self.accounts.is_empty()
    }
}

fn session_settings_empty(settings: &SessionSettings) -> bool {
    settings == &SessionSettings::default()
}

/// A model identity recorded in session history, not a runtime selection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedModel {
    pub api: String,
    pub name: String,
}

/// Recorded settings before a main user message. Missing axes are unknown,
/// not defaults. Environment values and live display preferences are excluded.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<RecordedModel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oracle_model: Option<RecordedModel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oracle_thinking: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oracle_speed: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oracle_verbosity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verbosity: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub accounts: BTreeMap<String, String>,
}

/// Sets one session environment value, or removes the key when `value` is null.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnvRequest {
    pub key: String,
    /// Empty strings are values. Null or an absent field removes the key.
    pub value: Option<String>,
}

/// Resolve an explicit stored thread or the session's first surviving user thread.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenTargetRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thread: Option<ThreadId>,
}

/// A null thread confirms an unsaved original draft. The field is required.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OpenTargetResponse {
    #[serde(deserialize_with = "required_nullable_thread")]
    pub thread: Option<ThreadId>,
}

fn required_nullable_thread<'de, D>(deserializer: D) -> Result<Option<ThreadId>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<ThreadId>::deserialize(deserializer)
}

/// Sets or clears a thread's name, including an unsaved draft.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TagRequest {
    /// The label to set. Empty or whitespace-only clears the thread's name,
    /// so setting and clearing are one route, and an absent field reads the
    /// same as an empty one.
    #[serde(default)]
    pub tag: String,
}

/// Sets or clears a session's archived bit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveRequest {
    /// The bit to leave the session with. `false` unarchives, so setting and
    /// clearing are one route, and an absent field reads as `false` the same
    /// way a blank [`TagRequest`] clears a label.
    #[serde(default)]
    pub archived: bool,
}

/// The effect of deleting the addressed thread or session. A confirmation
/// echoes the preview, including its opaque revision.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Deletion {
    pub session_deleted: bool,
    pub threads: u64,
    pub entries: u64,
    pub agents: u64,
    pub revision: String,
}

/// Without a confirmation, only preview the deletion.
#[derive(Clone, Debug, Serialize)]
pub struct DeleteRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confirm: Option<Deletion>,
}

/// The body of a JSON command with no fields.
///
/// This is distinct from a bodyless HTTP method. A route that uses this type is
/// a JSON command whose accepted bodies are absent, blank, or `{}`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct EmptyRequest {}

/// A protocol-defined JSON command body.
///
/// Implemented only by the request models in this crate. HTTP boundaries use
/// [`decode_request`] rather than deserializing these models directly so shared
/// observation models keep their additive decoding behavior.
pub trait RequestBody: request::Sealed {}

impl<T> RequestBody for T where T: request::Sealed {}

/// A JSON command body did not match its closed request schema.
///
/// The display text is deliberately generic. Unknown keys may contain terminal
/// controls or other peer-supplied text, and request failures do not expose a
/// stable field-or-path distinction.
#[derive(Debug)]
pub struct RequestDecodeError {
    source: serde_json::Error,
}

impl fmt::Display for RequestDecodeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("malformed request body")
    }
}

impl std::error::Error for RequestDecodeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// Decode one protocol-defined JSON command with recursive unknown-field
/// rejection.
///
/// An absent or ASCII-whitespace-only body reads as `{}`. Each request has a
/// closed schema, with private request-only views of shared nested models, so
/// decoding the same shared model as an observation remains tolerant.
pub fn decode_request<T>(body: &[u8]) -> Result<T, RequestDecodeError>
where
    T: RequestBody,
{
    let body = if body.iter().all(u8::is_ascii_whitespace) {
        b"{}".as_slice()
    } else {
        body
    };
    T::decode(body).map_err(|source| RequestDecodeError { source })
}

/// Server identity and protocol version.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub protocol: u32,
    pub app_version: String,
    pub host_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_directory: Option<PathBuf>,
    /// What this host calls itself, for a reader rather than for addressing.
    ///
    /// Display metadata and never an id: sessions are namespaced by
    /// [`Self::host_id`] and a client that showed a name still addresses the
    /// host by the id. Names may collide, two clones of one repo being the
    /// obvious case, and that is accepted the way a thread tag's collisions
    /// are.
    ///
    /// The host is the authority: it states the name at startup and there is
    /// no rename over the wire. Absent means the peer offers none, from an
    /// older host or a working directory that made no legal name, and a
    /// reader falls back to the id. A present one satisfies
    /// [`normalize_host_name`], though a reader that paints it should apply
    /// that itself rather than trust the sender.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// Longest host name we carry, in bytes.
///
/// A name labels a group header in a 24-column strip, so anything near this
/// is elided on screen long before it gets here. The cap bounds the payload,
/// not the display.
pub const MAX_HOST_NAME_BYTES: usize = 80;

/// Why a host name was refused.
///
/// The sentences state the rule without naming their subject: the surface
/// that renders one already says which field it is refusing (`--name:` on the
/// flag).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostNameError {
    /// Longer than [`MAX_HOST_NAME_BYTES`] after trimming.
    TooLong { bytes: usize },
    /// Carries a control character, which includes the escape a name would
    /// otherwise smuggle into a terminal that paints it.
    Control,
}

impl fmt::Display for HostNameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HostNameError::TooLong { bytes } => write!(
                f,
                "at most {MAX_HOST_NAME_BYTES} bytes, and this one is {bytes}"
            ),
            HostNameError::Control => write!(f, "a single line, with no control characters"),
        }
    }
}

impl std::error::Error for HostNameError {}

/// Validate and normalize a name a host reports for itself.
///
/// The one rule behind [`Hello::name`] and [`DirectoryHost::name`]: a host
/// states a name that satisfies it, a gateway republishes what it was told,
/// and a reader applies this before painting, so the three cannot drift
/// apart.
///
/// `Ok(None)` covers everything that names nothing, so a caller treats "no
/// name" and "a name that is blank" as one case. Surrounding whitespace is
/// trimmed, because a name that differs from another only by padding reads as
/// the same label.
///
/// Control characters are refused rather than stripped: a name reaches a
/// terminal, and the newline and the escape in one are a rendering hazard
/// rather than a label. Refusing also keeps a rewritten name from claiming to
/// be something the operator did not type.
///
/// Deliberately the same rule as a thread tag's (`aj_session::normalize_tag`)
/// over a field with a different owner. The two crates are siblings with no
/// edge between them, so the rule is stated twice on purpose. They are free to
/// diverge, and a change to what a label may contain is worth making in both.
pub fn normalize_host_name(name: &str) -> Result<Option<String>, HostNameError> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().any(char::is_control) {
        return Err(HostNameError::Control);
    }
    if trimmed.len() > MAX_HOST_NAME_BYTES {
        return Err(HostNameError::TooLong {
            bytes: trimmed.len(),
        });
    }
    Ok(Some(trimmed.to_string()))
}

/// One session in the host or gateway directory.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSummary {
    /// Outside this host's startup project. Explicit addresses still resolve
    /// here, but unnamed continuation and ordinary lists skip this row.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub other_project: bool,
    /// Stored user threads in creation order. The first is the session's
    /// default. A draft has no stored thread yet.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub threads: Vec<ThreadSummary>,
    pub id: String,
    pub live: bool,
    /// Any agent turn, compaction, or background task is running in the session.
    /// Unlike `Frame::State::working`, this is not scoped to Main.
    pub working: bool,
    /// The session's durable high-water mark. A host sets it exactly when
    /// [`Self::live`] is set, and a reader may rely on that only as
    /// far as it trusts the host: nothing on this type enforces it, because
    /// nothing reads the field without also reading `live`.
    ///
    /// A cold row has none. Nothing in a log records its entry count, so an
    /// exact position costs a read of the whole file, and the protocol
    /// forbids using a list-observed position as a cursor anyway.
    /// [`Self::last_activity`] is the signal a cold row carries instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seq: Option<u64>,
    /// When the session last did something, on the host's clock: the last
    /// durable event for a live row, the log file's modification time for a
    /// cold one.
    ///
    /// A client records this at view time and compares it against later rows
    /// to derive the unseen-output glyph. Both sides of that
    /// comparison are host clock, so the client never consults its own.
    pub last_activity: DateTime<Utc>,
    /// The first thread's name, or the draft's name before its first commit.
    ///
    /// Display metadata and never an id: a client shows it in a row
    /// instead of the id, and addresses the session by [`Self::id`] all the
    /// same.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    /// Which enrolled host the row belongs to.
    ///
    /// A gateway fills this in as it merges its hosts' directories, and a
    /// plain host's rows carry nothing: they are all its own. Clients group by
    /// it and must not derive it from [`Self::id`], which is opaque.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default)]
    pub unreachable: bool,
    /// Whether the user has put the session away.
    ///
    /// Display metadata with no lifecycle meaning: an archived session keeps
    /// its log, its lock and any turn it is running. It changes only by the
    /// archive command, so nothing a session does clears it, and what a client
    /// makes of it is the client's own business.
    ///
    /// Absent reads as unarchived, which is what an older host's rows say and
    /// what the great majority of rows say, so the key is written only when it
    /// is set.
    #[serde(default, skip_serializing_if = "unset")]
    pub archived: bool,
}

/// A bit whose false is its absence on the wire, so a row carries the key only
/// when it is set.
///
/// Shared by every such bit rather than one predicate per field: what it means
/// is "this reads false when the key is missing", which is one rule.
fn unset(flag: &bool) -> bool {
    !flag
}

/// The complete session directory returned by the sessions read.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionList {
    pub sessions: Vec<SessionSummary>,
    /// The hosts a gateway has enrolled, empty from a plain host.
    ///
    /// The same field a gateway's `list` frames carry, because the read and the
    /// frames are one payload: a client that reads the directory and a client
    /// that watches it must not disagree about which hosts there are.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hosts: Vec<DirectoryHost>,
}

/// One enrolled host in a gateway's directory.
///
/// Carried alongside the rows rather than derived from them, because a gateway
/// holds a host's rows only for as long as that host has sent them: across a
/// restart it holds none for a host it cannot reach, and it stores none
/// deliberately. A client renders such a host as an empty group rather than as
/// nothing, which is what keeps "unreachable, contents unknown" tellable from
/// "no such host".
///
/// A gateway names each host by exactly one of [`Self::id`] and
/// [`Self::address`], and carries [`Self::name`] on top of that when the host
/// reported one: a client labels a group by the name, else the id, else the
/// address, and addresses that host's sessions by the id either way. The
/// working directory is likewise the host's own report, carried here because a
/// gateway's endpoint-level [`Hello`] deliberately describes no one host.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectoryHost {
    /// The id this host's sessions are namespaced under, in the vocabulary
    /// [`SessionSummary::host`] and [`HostSummary::id`] use.
    ///
    /// Absent for a host the gateway has never spoken to: an id is learned by
    /// asking the host, and a gateway does not invent one, because ids namespace
    /// sessions and a made-up one would poison every client's state the moment
    /// the real id arrived. Such a host carries
    /// [`Self::address`] instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Where this host is enrolled, carried only while it has no id.
    ///
    /// A label and never an id: nothing addresses a session or a host by it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    /// What the host called itself when the gateway last heard from it, to be
    /// republished as [`Hello::name`] stated it.
    ///
    /// A third label rather than a replacement for the two above: a client
    /// labels a group by the name, and still addresses that host's sessions by
    /// [`Self::id`]. Absent for a host that reported none and for one the
    /// gateway has never spoken to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The directory this host serves, as [`Hello::working_directory`] reported
    /// it at the latest contact.
    ///
    /// Per-host presentation state rather than an address. A gateway client
    /// uses the focused session's host row, so moving focus across hosts moves
    /// the directory it shows. Absent means unknown, from an older gateway or a
    /// host this gateway has not spoken to in this process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_directory: Option<PathBuf>,
    /// The gateway's control connection to this host is down, which is what
    /// [`SessionSummary::unreachable`] says about each of its rows.
    #[serde(default)]
    pub unreachable: bool,
}

/// The directory a gateway composes from its hosts: their rows as
/// they wrote them, and the hosts themselves.
///
/// The writer's view of what [`SessionList`] reads. The rows stay unparsed
/// because a gateway owns three of their fields and passes the rest through, so
/// a typed re-encode here would drop a newer host's. One value
/// serves both places the directory appears, the sessions read and the `list`
/// frames, so the two cannot drift.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergedDirectory {
    pub sessions: Vec<RawObject>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hosts: Vec<DirectoryHost>,
}

impl MergedDirectory {
    /// This directory as the `list` frame a client of a gateway receives.
    pub fn as_frame(&self) -> DirectoryFrame<'_> {
        DirectoryFrame {
            sessions: &self.sessions,
            hosts: &self.hosts,
        }
    }
}

/// A [`MergedDirectory`] written as a `list` frame.
#[derive(Serialize)]
#[serde(tag = "kind", rename = "list")]
pub struct DirectoryFrame<'a> {
    sessions: &'a [RawObject],
    #[serde(skip_serializing_if = "no_hosts")]
    hosts: &'a [DirectoryHost],
}

/// Empty reads as absent, so a gateway with nothing enrolled writes the same
/// `list` frame a plain host does.
fn no_hosts(hosts: &&[DirectoryHost]) -> bool {
    hosts.is_empty()
}

/// Wall-clock summary of one background task.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskSummary {
    pub id: TaskId,
    pub owner: AgentId,
    /// Originating tool call used to route task updates to its launch cell.
    pub call_id: String,
    pub kind: TaskKind,
    pub label: String,
    pub status: TaskStatus,
    pub started_at: DateTime<Utc>,
}

/// The complete background task table for a session.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskTable {
    pub tasks: Vec<TaskSummary>,
}

/// Maximum number of raw output bytes returned by one task-output read.
pub const TASK_OUTPUT_CHUNK_BYTES: usize = 64 * 1024;

/// A byte range of a retained task's interleaved output. `total_bytes` is the
/// file length captured before reading. Append-only output may grow afterward.
/// Bytes are not decoded, so invalid UTF-8 and split code points are preserved.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskOutput {
    pub id: TaskId,
    pub status: TaskStatus,
    pub offset: u64,
    pub total_bytes: u64,
    pub bytes: Vec<u8>,
}

/// Pending messages for one agent in a session.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentQueue {
    pub agent_id: AgentId,
    pub steering: Vec<AgentMessage>,
    pub follow_up: Vec<AgentMessage>,
}

/// The complete pending-message state for a session.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct QueueState {
    pub queues: Vec<AgentQueue>,
}

/// Where an enrollment came from, which decides whether it can be withdrawn
/// over the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostSource {
    /// Named by the gateway's configuration file, and so the file's to remove.
    Config,
    /// Enrolled over the wire, and so the gateway's to remember.
    Dynamic,
}

/// The address of a host to enroll on a gateway.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnrollHostRequest {
    /// `<host>:<port>` or a full `http(s)://` URL.
    ///
    /// A plain string rather than a parsed address, because it is what a peer
    /// of any age can produce. The gateway normalizes and refuses it.
    pub address: String,
}

/// Closed request-context representations.
///
/// Simple commands decode directly through their strict public models. Private
/// schemas handle flattened requests and keep shared content models tolerant in
/// observations and persisted messages. Conversion happens only after the
/// complete command body has matched its schema.
mod request {
    use super::*;

    pub trait Sealed: Sized {
        fn decode(body: &[u8]) -> Result<Self, serde_json::Error>;
    }

    macro_rules! request_body {
        ($request:ty, $strict:ty, $convert:expr) => {
            impl Sealed for $request {
                fn decode(body: &[u8]) -> Result<Self, serde_json::Error> {
                    serde_json::from_slice::<$strict>(body).map($convert)
                }
            }
        };
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct StrictTextContent {
        text: String,
        #[serde(default)]
        text_signature: Option<String>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct StrictImageContent {
        data: String,
        mime_type: String,
    }

    #[derive(Deserialize)]
    #[serde(tag = "type")]
    enum StrictUserContent {
        #[serde(rename = "text")]
        Text(StrictTextContent),
        #[serde(rename = "image")]
        Image(StrictImageContent),
    }

    impl From<StrictUserContent> for UserContent {
        fn from(content: StrictUserContent) -> Self {
            match content {
                StrictUserContent::Text(content) => Self::Text(TextContent {
                    text: content.text,
                    text_signature: content.text_signature,
                }),
                StrictUserContent::Image(content) => Self::Image(ImageContent {
                    data: content.data,
                    mime_type: content.mime_type,
                }),
            }
        }
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct StrictTextPrompt {
        text: String,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct StrictContentPrompt {
        content: Vec<StrictUserContent>,
    }

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StrictPromptInput {
        Text(StrictTextPrompt),
        Content(StrictContentPrompt),
    }

    impl From<StrictPromptInput> for PromptInput {
        fn from(input: StrictPromptInput) -> Self {
            match input {
                StrictPromptInput::Text(input) => Self::Text { text: input.text },
                StrictPromptInput::Content(input) => Self::Content {
                    content: input.content.into_iter().map(Into::into).collect(),
                },
            }
        }
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct StrictCreateSessionRequest {
        #[serde(default)]
        host: Option<String>,
        #[serde(default)]
        settings: Option<SessionSettings>,
        #[serde(default)]
        prompt: Option<StrictPromptInput>,
        #[serde(default)]
        tag: Option<String>,
        #[serde(default)]
        env: Option<BTreeMap<String, String>>,
    }

    request_body!(
        CreateSessionRequest,
        StrictCreateSessionRequest,
        |request: StrictCreateSessionRequest| CreateSessionRequest {
            host: request.host,
            settings: request.settings,
            prompt: request.prompt.map(Into::into),
            tag: request.tag,
            env: request.env,
        }
    );

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct StrictTextPromptRequest {
        #[serde(default)]
        agent: Option<AgentId>,
        text: String,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct StrictContentPromptRequest {
        #[serde(default)]
        agent: Option<AgentId>,
        content: Vec<StrictUserContent>,
    }

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum StrictPromptRequest {
        Text(StrictTextPromptRequest),
        Content(StrictContentPromptRequest),
    }

    request_body!(
        PromptRequest,
        StrictPromptRequest,
        |request: StrictPromptRequest| match request {
            StrictPromptRequest::Text(request) => PromptRequest {
                agent: request.agent,
                input: PromptInput::Text { text: request.text },
            },
            StrictPromptRequest::Content(request) => PromptRequest {
                agent: request.agent,
                input: PromptInput::Content {
                    content: request.content.into_iter().map(Into::into).collect(),
                },
            },
        }
    );

    request_body!(SteerRequest, SteerRequest, |request| request);

    request_body!(CancelRequest, CancelRequest, |request| request);
    request_body!(KillAgentRequest, KillAgentRequest, |request| request);

    request_body!(QueueRequest, QueueRequest, |request| request);

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct StrictGoalRequest {
        action: StrictGoalAction,
        expected_goal_id: Option<String>,
    }

    // Empty struct variants enforce the closed request schema even for actions
    // with no payload. Serde's internally tagged unit variants discard extras.
    #[derive(Deserialize)]
    #[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
    enum StrictGoalAction {
        Get {},
        Create {
            objective: String,
            token_budget: Option<u64>,
        },
        Edit {
            objective: String,
        },
        SetBudget {
            token_budget: Option<u64>,
        },
        Replace {
            objective: String,
            token_budget: Option<u64>,
        },
        Pause {},
        Resume {},
        Clear {},
        Complete {},
        Block {},
    }

    request_body!(
        GoalRequest,
        StrictGoalRequest,
        |request: StrictGoalRequest| {
            use aj_agent::goal::GoalAction;
            GoalRequest {
                action: match request.action {
                    StrictGoalAction::Get {} => GoalAction::Get,
                    StrictGoalAction::Create {
                        objective,
                        token_budget,
                    } => GoalAction::Create {
                        objective,
                        token_budget,
                    },
                    StrictGoalAction::Edit { objective } => GoalAction::Edit { objective },
                    StrictGoalAction::SetBudget { token_budget } => {
                        GoalAction::SetBudget { token_budget }
                    }
                    StrictGoalAction::Replace {
                        objective,
                        token_budget,
                    } => GoalAction::Replace {
                        objective,
                        token_budget,
                    },
                    StrictGoalAction::Pause {} => GoalAction::Pause,
                    StrictGoalAction::Resume {} => GoalAction::Resume,
                    StrictGoalAction::Clear {} => GoalAction::Clear,
                    StrictGoalAction::Complete {} => GoalAction::Complete,
                    StrictGoalAction::Block {} => GoalAction::Block,
                },
                expected_goal_id: request.expected_goal_id,
            }
        }
    );

    request_body!(CompactRequest, CompactRequest, |request| request);

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct StrictSettingsRequest {
        #[serde(default)]
        persist: PersistAction,
        #[serde(default)]
        agent: Option<AgentId>,
        #[serde(default)]
        model: Option<ModelSelection>,
        #[serde(default)]
        oracle_model: Option<ModelSelection>,
        #[serde(default)]
        oracle_thinking: Option<String>,
        #[serde(default)]
        oracle_verbosity: Option<String>,
        #[serde(default)]
        thinking: Option<String>,
        #[serde(default)]
        thinking_display: Option<String>,
        #[serde(default)]
        speed: Option<String>,
        #[serde(default)]
        verbosity: Option<String>,
    }

    request_body!(
        SettingsRequest,
        StrictSettingsRequest,
        |request: StrictSettingsRequest| SettingsRequest {
            persist: request.persist,
            agent: request.agent,
            change: SessionSettings {
                model: request.model,
                oracle_model: request.oracle_model,
                oracle_thinking: request.oracle_thinking,
                oracle_verbosity: request.oracle_verbosity,
                thinking: request.thinking,
                thinking_display: request.thinking_display,
                speed: request.speed,
                verbosity: request.verbosity,
                account: None,
            },
        }
    );

    #[derive(Deserialize)]
    #[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
    enum StrictForkStart {
        Prompt {
            input: StrictPromptInput,
        },
        Goal {
            objective: String,
            token_budget: Option<u64>,
        },
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct StrictForkRequest {
        at: ForkPoint,
        #[serde(default)]
        changes: ThreadChanges,
        start: StrictForkStart,
    }

    request_body!(
        ForkRequest,
        StrictForkRequest,
        |request: StrictForkRequest| ForkRequest {
            at: request.at,
            changes: request.changes,
            start: match request.start {
                StrictForkStart::Prompt { input } => ForkStart::Prompt {
                    input: input.into()
                },
                StrictForkStart::Goal {
                    objective,
                    token_budget,
                } => ForkStart::Goal {
                    objective,
                    token_budget
                },
            },
        }
    );

    request_body!(EnvRequest, EnvRequest, |request| request);
    request_body!(AccountRequest, AccountRequest, |request| request);
    request_body!(UsageResetRequest, UsageResetRequest, |request| request);
    request_body!(ConfigEdit, ConfigEdit, |request| request);
    request_body!(SkillToggle, SkillToggle, |request| request);

    request_body!(TagRequest, TagRequest, |request| request);
    request_body!(OpenTargetRequest, OpenTargetRequest, |request| request);

    request_body!(ArchiveRequest, ArchiveRequest, |request| request);

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct StrictDeleteRequest {
        confirm: Option<StrictDeletion>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct StrictDeletion {
        session_deleted: bool,
        threads: u64,
        entries: u64,
        agents: u64,
        revision: String,
    }

    request_body!(
        DeleteRequest,
        StrictDeleteRequest,
        |request: StrictDeleteRequest| DeleteRequest {
            confirm: request.confirm.map(|plan| Deletion {
                session_deleted: plan.session_deleted,
                threads: plan.threads,
                entries: plan.entries,
                agents: plan.agents,
                revision: plan.revision,
            }),
        }
    );

    impl<'de> Deserialize<'de> for EmptyRequest {
        fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
        where
            D: Deserializer<'de>,
        {
            struct EmptyObjectVisitor;

            impl<'de> Visitor<'de> for EmptyObjectVisitor {
                type Value = EmptyRequest;

                fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                    formatter.write_str("an empty JSON object")
                }

                fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
                where
                    A: MapAccess<'de>,
                {
                    if map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {
                        return Err(A::Error::custom("unexpected field in empty request"));
                    }
                    Ok(EmptyRequest {})
                }
            }

            deserializer.deserialize_map(EmptyObjectVisitor)
        }
    }

    request_body!(EmptyRequest, EmptyRequest, |request| request);

    request_body!(EnrollHostRequest, EnrollHostRequest, |request| request);
}

/// One enrolled host in a gateway's host table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostSummary {
    /// The id the host reports for itself, which is the namespace its sessions
    /// appear under and the vocabulary a directory row's `host` field and a
    /// create's `host` field use.
    ///
    /// Absent only for a configured host that has never answered: a gateway
    /// cannot invent an id for a store it has not spoken to, and a dynamic
    /// enrollment always has one, because reaching the host is what enrolling
    /// it means.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub address: String,
    pub source: HostSource,
    /// Whether the gateway's control connection to this host is up.
    pub connected: bool,
    /// How many of this host's sessions are in the merged directory.
    pub sessions: usize,
    /// Why the last connection attempt did not succeed, when one did not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// The complete enrolled-host table returned by a gateway.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostList {
    pub hosts: Vec<HostSummary>,
}

/// Structured body returned for an unsuccessful request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorResponse {
    pub code: String,
    pub message: String,
}

/// Where a client's view of one session stands: the epoch it applied
/// under, and the position of the last entry it holds.
///
/// A client offers this on re-attach and a server decides whether it can
/// serve a suffix from it. It travels in a stream request as
/// `<epoch>:<seq>`, which is what [`fmt::Display`] and [`str::parse`]
/// implement here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cursor {
    pub epoch: String,
    pub seq: u64,
}

impl Serialize for Cursor {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Cursor {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(D::Error::custom)
    }
}

impl fmt::Display for Cursor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.epoch, self.seq)
    }
}

impl std::str::FromStr for Cursor {
    type Err = CursorParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        // Split at the last colon: an epoch is opaque to the client that
        // echoes it back, so it may hold one even though the tokens this
        // host mints do not.
        let (epoch, seq) = s
            .rsplit_once(':')
            .ok_or(CursorParseError::MissingSeparator)?;
        if epoch.is_empty() {
            return Err(CursorParseError::EmptyEpoch);
        }
        Ok(Self {
            epoch: epoch.to_string(),
            seq: seq.parse().map_err(|_| CursorParseError::InvalidSeq)?,
        })
    }
}

/// A cursor string does not have the `<epoch>:<seq>` shape.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CursorParseError {
    MissingSeparator,
    EmptyEpoch,
    InvalidSeq,
}

impl fmt::Display for CursorParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingSeparator => write!(f, "a cursor is <epoch>:<seq>"),
            Self::EmptyEpoch => write!(f, "a cursor's epoch must not be empty"),
            Self::InvalidSeq => write!(f, "a cursor's seq must be a non-negative integer"),
        }
    }
}

impl std::error::Error for CursorParseError {}

/// A known domain event or an unknown event retained for forwarding.
#[derive(Clone, Debug)]
pub enum DecodedAgentEvent {
    Known(DecodedKnown<AgentEvent>),
    Unknown {
        event_type: String,
        raw: Box<RawValue>,
    },
}

/// A typed value paired with its original JSON when it came from the wire.
///
/// The retained JSON remains the serialization source so additive fields and
/// number spellings survive forwarding. Locally constructed values have no
/// retained JSON and serialize from the typed value instead.
#[derive(Clone, Debug)]
pub struct DecodedKnown<T> {
    value: T,
    raw: Option<Box<RawValue>>,
}

impl<T> DecodedKnown<T> {
    fn from_wire(value: T, raw: Box<RawValue>) -> Self {
        Self {
            value,
            raw: Some(raw),
        }
    }

    fn local(value: T) -> Self {
        Self { value, raw: None }
    }

    /// Returns the decoded typed value.
    pub fn value(&self) -> &T {
        &self.value
    }

    /// Consumes the wrapper and returns the decoded typed value.
    pub fn into_value(self) -> T {
        self.value
    }

    /// Returns the original JSON for a value decoded from the wire.
    pub fn raw_json(&self) -> Option<&RawValue> {
        self.raw.as_deref()
    }

    fn value_mut(&mut self) -> &mut T {
        &mut self.value
    }
}

impl From<AgentEvent> for DecodedAgentEvent {
    fn from(event: AgentEvent) -> Self {
        Self::Known(DecodedKnown::local(event))
    }
}

impl DecodedAgentEvent {
    /// The decoded event, or `None` for an event type this build does not
    /// know. An endpoint client skips the unknown case before its reducer,
    /// only a gateway forwards it.
    pub fn known(&self) -> Option<&AgentEvent> {
        match self {
            Self::Known(event) => Some(event.value()),
            Self::Unknown { .. } => None,
        }
    }
}

/// The wire form of an event is its in-process serde form, except
/// `MessageUpdate`: its `message` is the cumulative `event.partial` again, so
/// the wire omits it and the decoder rebuilds it. Sending both would double
/// the bytes of the stream's highest-volume event for no information.
impl Serialize for DecodedAgentEvent {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            Self::Known(event) => match (&event.raw, &event.value) {
                (Some(raw), _) => raw.serialize(serializer),
                (
                    None,
                    AgentEvent::MessageUpdate {
                        agent_id, event, ..
                    },
                ) => MessageUpdateWire { agent_id, event }.serialize(serializer),
                (None, value) => value.serialize(serializer),
            },
            Self::Unknown { raw, .. } => raw.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for DecodedAgentEvent {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = Box::<RawValue>::deserialize(deserializer)?;
        let EventTag { event_type } = serde_json::from_str(raw.get()).map_err(D::Error::custom)?;
        if event_type == "message_update" {
            let MessageUpdateWire::<AgentId, AssistantMessageEvent> { agent_id, event } =
                serde_json::from_str(raw.get()).map_err(D::Error::custom)?;
            // Wrapped exactly as the agent wraps the partial it emits.
            let message = AgentMessage::wire(Message::Assistant(event.partial().clone()));
            let event = AgentEvent::MessageUpdate {
                agent_id,
                message,
                event,
            };
            Ok(Self::Known(DecodedKnown::from_wire(event, raw)))
        } else if is_known_event_type(&event_type) {
            let event: AgentEvent = serde_json::from_str(raw.get()).map_err(D::Error::custom)?;
            Ok(Self::Known(DecodedKnown::from_wire(event, raw)))
        } else {
            Ok(Self::Unknown { event_type, raw })
        }
    }
}

/// `AgentEvent::MessageUpdate` without its duplicate `message`.
#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename = "message_update")]
struct MessageUpdateWire<A, E> {
    agent_id: A,
    event: E,
}

#[derive(Deserialize)]
struct EventTag {
    #[serde(rename = "type")]
    event_type: String,
}

/// How Main's latest driven turn ended. This is runtime state, not log history.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnOutcome {
    Completed,
    Cancelled,
    Failed,
    Waiting,
}

/// One item on the unified event stream.
#[derive(Clone, Debug)]
pub enum Frame {
    /// Something in flight: a stream delta, tool progress, a lifecycle
    /// bracket, a notice. Nothing is rebuilt from it.
    Event {
        session: String,
        thread: Option<ThreadId>,
        epoch: String,
        event: DecodedAgentEvent,
    },
    /// Committed entries of the session, by position: what an attach
    /// block is made of, and one frame per commit afterwards.
    Entries {
        session: String,
        thread: Option<ThreadId>,
        epoch: String,
        /// Present on the first such frame of a block that starts afresh:
        /// what a reader of the window needs and cannot derive from it.
        start: Option<ViewStart>,
        entries: Entries<SentEntry>,
    },
    State {
        session: String,
        thread: Option<ThreadId>,
        epoch: String,
        /// Whether this frame opens an attach block, which is how a client tells
        /// a block's opening from the `state` a host sends whenever what it
        /// says changes: the frame says so itself. An opening is part of
        /// its block, so it is reliable rather than lossy.
        opens_block: bool,
        working: bool,
        /// Main's latest driven turn result. Null while working or unknown.
        /// Attach outcomes describe current state, not fresh completion.
        turn_outcome: Option<TurnOutcome>,
        /// Whether the process that ran Main's last turn ended before the
        /// turn did. It belongs to the thread the selected branch
        /// ends in and holds until a turn starts there. A host without the
        /// field decodes as false.
        turn_interrupted: bool,
        settings: AgentSettings,
        /// Oracle settings staged for the next main turn. Absent when unresolved
        /// or when the host has no Oracle support.
        oracle_settings: Option<AgentSettings>,
        /// Main's thread-local goal. Null clears it, and an absent field from
        /// a host without goal support also decodes as no goal.
        goal: Option<aj_agent::goal::Goal>,
        /// A problem with the host-side credentials for `settings.provider`,
        /// when the host could not confirm that inference can authenticate.
        /// Present on an attach block's opening state only. Live state updates
        /// omit it.
        credential_warning: Option<String>,
        /// The sub-agents the host runs. A host without the field decodes
        /// as running none.
        sub_agents: LiveSubAgents,
        /// The agents of the selected thread that task notifications wait
        /// for, with how many. Not an entry until it is delivered. An
        /// agent that is not named has none, and a host without the field
        /// decodes as none waiting.
        task_notifications: Vec<WaitingNotifications>,
        /// The notice a session that is not stored yet opens with: the
        /// context it was assembled from. Present while the session is a
        /// draft. A draft has no entry to show it, and once the session
        /// is stored its `Context` entry does.
        draft_context: Option<String>,
    },
    /// Ends an attach block. Carries the session's background tasks and
    /// pending messages as of the block, because neither is an entry.
    CaughtUp {
        session: String,
        thread: Option<ThreadId>,
        epoch: String,
        /// Position of the session's last entry when the block was read.
        /// The client holds every entry of its thread up to it.
        last_seq: u64,
        tasks: TaskTable,
        queues: QueueState,
    },
    List {
        sessions: Vec<SessionSummary>,
        /// The hosts a gateway has enrolled, empty on a plain host's own frames.
        hosts: Vec<DirectoryHost>,
    },
    /// The error envelope (`code`, `message`, and per-code fields) as a stream
    /// frame, scoped to one session.
    ///
    /// Its first use is the per-session attach refusal: a named session the
    /// server cannot resolve produces this instead of an attach block, and the
    /// stream serves every other session it named. Reliable-transient, so it
    /// is neither dropped as lossy nor treated as durable.
    Error {
        session: String,
        thread: Option<ThreadId>,
        /// A stable snake_case token a client may branch on. A code this build
        /// does not know renders as its `message`.
        code: String,
        /// The human sentence, produced where the facts are and always
        /// sufficient on its own.
        message: String,
    },
    Reset {
        session: String,
        thread: Option<ThreadId>,
    },
    Heartbeat,
}

impl Frame {
    /// The owning user thread. Absent on host-wide frames and legacy or
    /// initial-draft session frames, never an instruction to change selection.
    pub fn thread(&self) -> Option<ThreadId> {
        match self {
            Self::Event { thread, .. }
            | Self::Entries { thread, .. }
            | Self::State { thread, .. }
            | Self::CaughtUp { thread, .. }
            | Self::Error { thread, .. }
            | Self::Reset { thread, .. } => *thread,
            Self::List { .. } | Self::Heartbeat => None,
        }
    }

    pub fn address(&self) -> Option<ThreadAddress> {
        Some(ThreadAddress {
            session: self.session()?.to_owned(),
            thread: self.thread()?,
        })
    }

    /// Route a frame produced by a thread runtime without changing its
    /// contents or epoch. Host-wide frames have no thread to set.
    pub fn set_thread(&mut self, id: ThreadId) {
        match self {
            Self::Event { thread, .. }
            | Self::Entries { thread, .. }
            | Self::State { thread, .. }
            | Self::CaughtUp { thread, .. }
            | Self::Error { thread, .. }
            | Self::Reset { thread, .. } => *thread = Some(id),
            Self::List { .. } | Self::Heartbeat => {}
        }
    }

    /// The session a session-scoped frame belongs to, `None` for the
    /// host-level kinds (`list`, `heartbeat`).
    pub fn session(&self) -> Option<&str> {
        match self {
            Self::Event { session, .. }
            | Self::Entries { session, .. }
            | Self::State { session, .. }
            | Self::CaughtUp { session, .. }
            | Self::Error { session, .. }
            | Self::Reset { session, .. } => Some(session),
            Self::List { .. } | Self::Heartbeat => None,
        }
    }

    /// Position of the last entry an `entries` frame carries, `None` for
    /// every other frame and for one without entries.
    pub fn durable_seq(&self) -> Option<u64> {
        match self {
            Self::Entries { entries, .. } => entries.last_seq(),
            _ => None,
        }
    }

    /// Whether the frame is lossy, i.e. a cumulative snapshot that a newer
    /// one supersedes. Only these may be coalesced or dropped.
    ///
    /// An event type this build does not know classifies as **reliable**,
    /// which is the safe side of the decision: an attach holds and flushes it
    /// rather than dropping it, and a client that cannot keep up is evicted
    /// rather than left missing it. A newer peer's lossy event costs a
    /// needless delivery that way, whereas the opposite default would drop a
    /// one-shot frame whose loss wedges the client.
    pub fn is_lossy(&self) -> bool {
        match self {
            Self::Event { event, .. } => matches!(
                event.known(),
                Some(AgentEvent::MessageUpdate { .. } | AgentEvent::ToolExecutionUpdate { .. })
            ),
            Self::State { opens_block, .. } => !opens_block,
            Self::List { .. } => true,
            Self::Entries { .. }
            | Self::CaughtUp { .. }
            | Self::Error { .. }
            | Self::Reset { .. }
            | Self::Heartbeat => false,
        }
    }

    fn rewrite_session(&mut self, replacement: &str) -> bool {
        let session = match self {
            Self::Event { session, .. }
            | Self::Entries { session, .. }
            | Self::State { session, .. }
            | Self::CaughtUp { session, .. }
            | Self::Error { session, .. }
            | Self::Reset { session, .. } => session,
            Self::List { .. } | Self::Heartbeat => return false,
        };
        replacement.clone_into(session);
        true
    }
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum FrameRef<'a> {
    Event {
        session: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        thread: &'a Option<ThreadId>,
        epoch: &'a str,
        event: &'a DecodedAgentEvent,
    },
    Entries {
        session: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        thread: &'a Option<ThreadId>,
        epoch: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        start: Option<&'a ViewStart>,
        #[serde(flatten)]
        entries: &'a Entries<SentEntry>,
    },
    State {
        session: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        thread: &'a Option<ThreadId>,
        epoch: &'a str,
        #[serde(skip_serializing_if = "unset")]
        opens_block: bool,
        working: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        turn_outcome: Option<TurnOutcome>,
        #[serde(skip_serializing_if = "unset")]
        turn_interrupted: bool,
        settings: &'a AgentSettings,
        #[serde(skip_serializing_if = "Option::is_none")]
        oracle_settings: Option<&'a AgentSettings>,
        goal: Option<&'a aj_agent::goal::Goal>,
        #[serde(skip_serializing_if = "Option::is_none")]
        credential_warning: Option<&'a str>,
        sub_agents: &'a LiveSubAgents,
        #[serde(skip_serializing_if = "<[_]>::is_empty")]
        task_notifications: &'a [WaitingNotifications],
        #[serde(skip_serializing_if = "Option::is_none")]
        draft_context: Option<&'a str>,
    },
    CaughtUp {
        session: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        thread: &'a Option<ThreadId>,
        epoch: &'a str,
        last_seq: u64,
        tasks: &'a [TaskSummary],
        queues: &'a [AgentQueue],
    },
    List {
        sessions: &'a [SessionSummary],
        #[serde(skip_serializing_if = "no_hosts")]
        hosts: &'a [DirectoryHost],
    },
    Error {
        session: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        thread: &'a Option<ThreadId>,
        code: &'a str,
        message: &'a str,
    },
    Reset {
        session: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        thread: &'a Option<ThreadId>,
    },
    Heartbeat,
}

impl Serialize for Frame {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let frame = match self {
            Self::Event {
                session,
                thread,
                epoch,
                event,
            } => FrameRef::Event {
                session,
                thread,
                epoch,
                event,
            },
            Self::Entries {
                session,
                thread,
                epoch,
                start,
                entries,
            } => FrameRef::Entries {
                session,
                thread,
                epoch,
                start: start.as_ref(),
                entries,
            },
            Self::State {
                session,
                thread,
                epoch,
                opens_block,
                working,
                turn_outcome,
                turn_interrupted,
                settings,
                oracle_settings,
                goal,
                credential_warning,
                sub_agents,
                task_notifications,
                draft_context,
            } => FrameRef::State {
                session,
                thread,
                epoch,
                opens_block: *opens_block,
                working: *working,
                turn_outcome: *turn_outcome,
                turn_interrupted: *turn_interrupted,
                settings,
                oracle_settings: oracle_settings.as_ref(),
                goal: goal.as_ref(),
                credential_warning: credential_warning.as_deref(),
                sub_agents,
                task_notifications,
                draft_context: draft_context.as_deref(),
            },
            Self::CaughtUp {
                session,
                thread,
                epoch,
                last_seq,
                tasks,
                queues,
            } => FrameRef::CaughtUp {
                session,
                thread,
                epoch,
                last_seq: *last_seq,
                tasks: &tasks.tasks,
                queues: &queues.queues,
            },
            Self::List { sessions, hosts } => FrameRef::List { sessions, hosts },
            Self::Error {
                session,
                thread,
                code,
                message,
            } => FrameRef::Error {
                session,
                thread,
                code,
                message,
            },
            Self::Reset { session, thread } => FrameRef::Reset { session, thread },
            Self::Heartbeat => FrameRef::Heartbeat,
        };
        frame.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Frame {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = Box::<RawValue>::deserialize(deserializer)?;
        let FrameTag { kind } = serde_json::from_str(raw.get()).map_err(D::Error::custom)?;
        match kind.as_str() {
            "event" => {
                let EventFrameFields {
                    session,
                    thread,
                    epoch,
                    event,
                } = serde_json::from_str(raw.get()).map_err(D::Error::custom)?;
                Ok(Self::Event {
                    session,
                    thread,
                    epoch,
                    event,
                })
            }
            "entries" => {
                let EntriesFrameFields {
                    session,
                    thread,
                    epoch,
                    start,
                    threads,
                    entries,
                } = serde_json::from_str(raw.get()).map_err(D::Error::custom)?;
                Ok(Self::Entries {
                    session,
                    thread,
                    epoch,
                    start,
                    entries: Entries { threads, entries },
                })
            }
            "state" => {
                let StateFrameFields {
                    session,
                    thread,
                    epoch,
                    opens_block,
                    working,
                    turn_outcome,
                    turn_interrupted,
                    settings,
                    oracle_settings,
                    goal,
                    credential_warning,
                    sub_agents,
                    task_notifications,
                    draft_context,
                } = serde_json::from_str(raw.get()).map_err(D::Error::custom)?;
                Ok(Self::State {
                    session,
                    thread,
                    epoch,
                    opens_block,
                    working,
                    turn_outcome,
                    turn_interrupted,
                    settings,
                    oracle_settings,
                    goal,
                    credential_warning,
                    sub_agents,
                    task_notifications,
                    draft_context,
                })
            }
            "caught_up" => {
                let CaughtUpFrameFields {
                    session,
                    thread,
                    epoch,
                    last_seq,
                    tasks,
                    queues,
                } = serde_json::from_str(raw.get()).map_err(D::Error::custom)?;
                Ok(Self::CaughtUp {
                    session,
                    thread,
                    epoch,
                    last_seq,
                    tasks: TaskTable { tasks },
                    queues: QueueState { queues },
                })
            }
            "list" => {
                let ListFrameFields { sessions, hosts } =
                    serde_json::from_str(raw.get()).map_err(D::Error::custom)?;
                Ok(Self::List { sessions, hosts })
            }
            "error" => {
                let ErrorFrameFields {
                    session,
                    thread,
                    code,
                    message,
                } = serde_json::from_str(raw.get()).map_err(D::Error::custom)?;
                Ok(Self::Error {
                    session,
                    thread,
                    code,
                    message,
                })
            }
            "reset" => {
                let ResetFrameFields { session, thread } =
                    serde_json::from_str(raw.get()).map_err(D::Error::custom)?;
                Ok(Self::Reset { session, thread })
            }
            "heartbeat" => Ok(Self::Heartbeat),
            _ => Err(D::Error::custom(format!("unknown frame kind {kind:?}"))),
        }
    }
}

#[derive(Deserialize)]
struct EventFrameFields {
    session: String,
    thread: Option<ThreadId>,
    epoch: String,
    event: DecodedAgentEvent,
}

#[derive(Deserialize)]
struct EntriesFrameFields {
    session: String,
    thread: Option<ThreadId>,
    epoch: String,
    #[serde(default)]
    start: Option<ViewStart>,
    #[serde(default)]
    threads: Vec<ThreadInfo>,
    entries: Vec<PlacedEntry<SentEntry>>,
}

#[derive(Deserialize)]
struct StateFrameFields {
    session: String,
    thread: Option<ThreadId>,
    epoch: String,
    #[serde(default)]
    opens_block: bool,
    working: bool,
    #[serde(default)]
    turn_outcome: Option<TurnOutcome>,
    #[serde(default)]
    turn_interrupted: bool,
    settings: AgentSettings,
    #[serde(default)]
    oracle_settings: Option<AgentSettings>,
    #[serde(default)]
    goal: Option<aj_agent::goal::Goal>,
    #[serde(default)]
    credential_warning: Option<String>,
    #[serde(default)]
    sub_agents: LiveSubAgents,
    #[serde(default)]
    task_notifications: Vec<WaitingNotifications>,
    #[serde(default)]
    draft_context: Option<String>,
}

#[derive(Deserialize)]
struct CaughtUpFrameFields {
    session: String,
    thread: Option<ThreadId>,
    epoch: String,
    last_seq: u64,
    tasks: Vec<TaskSummary>,
    queues: Vec<AgentQueue>,
}

#[derive(Deserialize)]
struct ListFrameFields {
    sessions: Vec<SessionSummary>,
    #[serde(default)]
    hosts: Vec<DirectoryHost>,
}

#[derive(Deserialize)]
struct ErrorFrameFields {
    session: String,
    thread: Option<ThreadId>,
    code: String,
    message: String,
}

#[derive(Deserialize)]
struct ResetFrameFields {
    session: String,
    thread: Option<ThreadId>,
}

/// A known protocol frame or an unknown frame retained for forwarding.
#[derive(Clone, Debug)]
pub enum DecodedFrame {
    Known(DecodedKnown<Frame>),
    Unknown { kind: String, raw: Box<RawValue> },
}

impl DecodedFrame {
    /// Read the top-level thread while preserving unknown frame payloads.
    pub fn thread(&self) -> Result<Option<ThreadId>, serde_json::Error> {
        let raw = match self {
            Self::Known(frame) => match frame.raw_json() {
                Some(raw) => raw,
                None => return Ok(frame.value().thread()),
            },
            Self::Unknown { raw, .. } => raw,
        };
        #[derive(Deserialize)]
        struct Target {
            thread: Option<ThreadId>,
        }
        Ok(serde_json::from_str::<Target>(raw.get())?.thread)
    }

    /// The frame's top-level session id, `None` for a host-scoped frame.
    ///
    /// The read side of [`Self::rewrite_session`], answering for the same
    /// field on the same terms, which is what lets a gateway namespace every
    /// frame the rewrite would touch, kinds this build does not know included.
    /// A frame decoded from the wire answers from the JSON it will
    /// forward, a locally built one from its variant. A `session` nested in a
    /// payload is not the frame's session and is not read. `None` comes back
    /// exactly where the rewrite returns `false`.
    ///
    /// A top-level `session` no id can be read from is an error rather than
    /// `None`: a value that is not a string, `null`, or a string token whose
    /// escapes do not decode. Session ids are strings on the wire, so such a frame is
    /// malformed, and only an unknown kind can carry one this far, a known kind
    /// is refused at decode. Both other answers would be worse. `None` would
    /// call the frame host-scoped while the rewrite still replaces the field, so
    /// a gateway would forward a session-scoped frame carrying the host's own
    /// id. Handing back the field's literal text would invent an id no host ever
    /// minted.
    ///
    /// The id comes back owned. A caller builds the replacement from it and
    /// hands that straight back to the rewrite, which borrows the frame
    /// mutably.
    pub fn session(&self) -> Result<Option<String>, serde_json::Error> {
        let raw = match self {
            // NOTE: For a known kind the typed value would answer too, and
            // identically, because its strict decode refuses a `session` that is
            // anything but one string. Reading the JSON anyway keeps the answer
            // tied to the bytes the rewrite writes into, so the two cannot drift
            // if that strictness ever loosens.
            Self::Known(frame) => match frame.raw_json() {
                Some(raw) => raw,
                // A locally built frame retains no JSON, so its variant is the
                // only source there is. The rewrite falls back the same way.
                None => return Ok(frame.value().session().map(str::to_string)),
            },
            Self::Unknown { raw, .. } => raw,
        };
        let TopLevelSession(session) = serde_json::from_str(raw.get())?;
        Ok(session)
    }

    /// Rewrites the frame's top-level session id, reporting whether it had
    /// one.
    ///
    /// A gateway calls this on every frame it forwards, kinds this build does
    /// not know included. What comes back out is the frame the
    /// host wrote, structurally unchanged apart from the id: top-level key
    /// order is not significant and byte identity is not promised, but nothing
    /// below the top level is parsed, so payloads and their number literals
    /// travel verbatim. A `session` nested in a payload is not the frame's
    /// session and is left alone.
    ///
    /// `false` says the frame has no top-level `session`, which makes it
    /// host-scoped (`list`, `heartbeat`, and any unknown kind that
    /// carries no id). Such a frame is handed back untouched rather than
    /// re-serialized. A frame decoded from the wire decides on the JSON it
    /// will forward, a locally built one on its variant.
    pub fn rewrite_session(&mut self, replacement: &str) -> Result<bool, serde_json::Error> {
        let raw = match &*self {
            Self::Known(frame) => frame.raw_json(),
            Self::Unknown { raw, .. } => Some(raw.as_ref()),
        }
        .map(|raw| raw.get().to_string());
        let Some(raw) = raw else {
            let Self::Known(frame) = self else {
                unreachable!("unknown frames always retain their raw JSON")
            };
            return Ok(frame.value_mut().rewrite_session(replacement));
        };

        let mut object: RawObject = serde_json::from_str(&raw)?;
        if !object.replace(
            SESSION_FIELD,
            &serde_json::value::to_raw_value(replacement)?,
        ) {
            return Ok(false);
        }
        let rewritten = serde_json::to_string(&object)?;
        *self = serde_json::from_str(&rewritten)?;
        Ok(true)
    }

    /// The rows of a `list` frame as their host wrote them, `None` for every
    /// other kind.
    ///
    /// The read a gateway needs to re-emit a directory under its own name: it
    /// owns `id`, `host` and `unreachable` on a row and passes everything else
    /// through, so it takes the rows unparsed rather than through
    /// [`SessionSummary`], which a re-encode would drop a newer host's fields
    /// from. A row's own nested values stay text for the same
    /// reason the rewrite leaves a payload alone.
    ///
    /// A frame decoded from the wire answers from the JSON it arrived as, a
    /// locally built one by encoding its typed rows, which is the same fallback
    /// [`Self::session`] makes.
    pub fn rows(&self) -> Result<Option<Vec<RawObject>>, serde_json::Error> {
        // An unknown kind is not `list`: a gateway forwards it whole rather than
        // merging it.
        let Self::Known(frame) = self else {
            return Ok(None);
        };
        let Frame::List { sessions, .. } = frame.value() else {
            return Ok(None);
        };
        let Some(raw) = frame.raw_json() else {
            return sessions
                .iter()
                .map(RawObject::encode)
                .collect::<Result<Vec<_>, _>>()
                .map(Some);
        };
        let ListRows { sessions } = serde_json::from_str(raw.get())?;
        Ok(Some(sessions))
    }
}

/// The rows of a `list` frame, unparsed, with every other field skipped.
#[derive(Deserialize)]
struct ListRows {
    sessions: Vec<RawObject>,
}

impl From<Frame> for DecodedFrame {
    fn from(frame: Frame) -> Self {
        Self::Known(DecodedKnown::local(frame))
    }
}

impl Serialize for DecodedFrame {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            Self::Known(frame) => match &frame.raw {
                Some(raw) => raw.serialize(serializer),
                None => frame.value.serialize(serializer),
            },
            Self::Unknown { raw, .. } => raw.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for DecodedFrame {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = Box::<RawValue>::deserialize(deserializer)?;
        let FrameTag { kind } = serde_json::from_str(raw.get()).map_err(D::Error::custom)?;
        if is_known_frame_kind(&kind) {
            let frame = serde_json::from_str(raw.get()).map_err(D::Error::custom)?;
            Ok(Self::Known(DecodedKnown::from_wire(frame, raw)))
        } else {
            Ok(Self::Unknown { kind, raw })
        }
    }
}

#[derive(Deserialize)]
struct FrameTag {
    kind: String,
}

/// A JSON object held as its top-level fields, every value left unparsed.
///
/// Flat by design. What edits an object here owns a named field or two of it and
/// must disturb nothing else, and keeping nested values as text is what puts a
/// payload's own `session`, or a row's own nested `id`, out of reach. It is also
/// what carries a peer's number literals through unrounded.
///
/// Key order is the order the object arrived in, and a duplicate key is kept as
/// two fields: an object edited here is re-emitted, not normalized.
#[derive(Clone, Debug)]
pub struct RawObject(Vec<(String, Box<RawValue>)>);

impl RawObject {
    /// The top-level fields of `value` as it serializes, with every nested value
    /// left as the JSON it produced.
    ///
    /// For a value built in process, which has no wire JSON of its own to keep.
    /// Fails when `value` does not serialize as a JSON object.
    pub fn encode<T>(value: &T) -> Result<Self, serde_json::Error>
    where
        T: ?Sized + Serialize,
    {
        serde_json::from_str(&serde_json::to_string(value)?)
    }

    /// The value of `key` decoded as `T`, `None` when the object has no such
    /// key.
    ///
    /// The last occurrence wins for a duplicate key, which is the one a reader
    /// that parses the object into a map takes. A value that is not a `T`,
    /// `null` included, is an error rather than a missing field: the field is
    /// there and says something this cannot read.
    pub fn get<T>(&self, key: &str) -> Result<Option<T>, serde_json::Error>
    where
        T: DeserializeOwned,
    {
        self.0
            .iter()
            .rev()
            .find(|(field, _)| field == key)
            .map(|(_, value)| serde_json::from_str(value.get()))
            .transpose()
    }

    /// Names `value` for `key`, so the object carries it afterwards either way:
    /// every occurrence of an existing key is replaced, and a key that is not
    /// there is appended.
    pub fn set<T>(&mut self, key: &str, value: &T) -> Result<(), serde_json::Error>
    where
        T: ?Sized + Serialize,
    {
        let value = serde_json::value::to_raw_value(value)?;
        if !self.replace(key, &value) {
            self.0.push((key.to_string(), value));
        }
        Ok(())
    }

    /// Replaces every occurrence of `key`, reporting whether it found one. A key
    /// that is not there is not added: this edits an object, it does not extend
    /// it.
    fn replace(&mut self, key: &str, replacement: &RawValue) -> bool {
        let mut replaced = false;
        for (field, value) in &mut self.0 {
            if field == key {
                // No early exit: a duplicate key is malformed for a known kind
                // and refused at decode, but an unknown frame is forwarded as
                // it arrived, and a reader downstream may take either
                // occurrence.
                replacement.clone_into(value);
                replaced = true;
            }
        }
        replaced
    }
}

/// Text equality field by field, in order.
///
/// What a gateway compares is what it would send, and a peer serializes an
/// unchanged row the same way twice, so this answers "has anything moved" without
/// parsing values back. Two structurally equal objects spelled differently do
/// compare unequal, which costs a republished snapshot and never a wrong one.
impl PartialEq for RawObject {
    fn eq(&self, other: &Self) -> bool {
        self.0.len() == other.0.len()
            && std::iter::zip(&self.0, &other.0).all(|((key, value), (other_key, other_value))| {
                key == other_key && value.get() == other_value.get()
            })
    }
}

impl Eq for RawObject {}

impl<'de> Deserialize<'de> for RawObject {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct RawObjectVisitor;

        impl<'de> Visitor<'de> for RawObjectVisitor {
            type Value = RawObject;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut fields = Vec::with_capacity(map.size_hint().unwrap_or(0));
                while let Some(field) = map.next_entry()? {
                    fields.push(field);
                }
                Ok(RawObject(fields))
            }
        }

        deserializer.deserialize_map(RawObjectVisitor)
    }
}

impl Serialize for RawObject {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (key, value) in &self.0 {
            map.serialize_entry(key, value)?;
        }
        map.end()
    }
}

/// The field a session-scoped frame names its session in, and the one
/// field of a frame a gateway rewrites.
const SESSION_FIELD: &str = "session";

/// The top-level `session` of a frame's JSON, with every other field skipped.
///
/// A gateway reads this for every frame it forwards, so nothing else is
/// materialized: no other key is allocated and no value is copied out. The
/// document is still walked once, which is what finding a top-level key costs
/// in JSON, and walking it rather than searching its text is what keeps a
/// payload's own `session` out of reach.
struct TopLevelSession(Option<String>);

impl<'de> Deserialize<'de> for TopLevelSession {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct TopLevelSessionVisitor;

        impl<'de> Visitor<'de> for TopLevelSessionVisitor {
            type Value = TopLevelSession;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut session = None;
                while let Some(key) = map.next_key::<TopLevelKey>()? {
                    match key {
                        // Read as a string, so a `session` that is not one is
                        // an error rather than an id this invented. The last
                        // occurrence wins if a duplicate key gets this far,
                        // which is the one a reader that parses the frame into
                        // a map takes.
                        TopLevelKey::Session => session = Some(map.next_value::<String>()?),
                        TopLevelKey::Other => {
                            map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(TopLevelSession(session))
            }
        }

        deserializer.deserialize_map(TopLevelSessionVisitor)
    }
}

/// Whether a top-level key is `session`, decided after JSON unescaping and
/// without allocating the key.
enum TopLevelKey {
    Session,
    Other,
}

impl<'de> Deserialize<'de> for TopLevelKey {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct TopLevelKeyVisitor;

        impl<'de> Visitor<'de> for TopLevelKeyVisitor {
            type Value = TopLevelKey;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object key")
            }

            fn visit_str<E>(self, key: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(match key {
                    SESSION_FIELD => TopLevelKey::Session,
                    _ => TopLevelKey::Other,
                })
            }
        }

        deserializer.deserialize_str(TopLevelKeyVisitor)
    }
}

/// The event types an `event` frame carries: what is in flight. What is
/// stored crosses the wire as its entry and has no event type.
fn is_known_event_type(event_type: &str) -> bool {
    matches!(
        event_type,
        "agent_start"
            | "agent_end"
            | "message_start"
            | "message_update"
            | "tool_execution_start"
            | "tool_execution_update"
            | "tool_execution_end"
            | "task_start"
            | "task_end"
            | "notice"
            | "warning"
            | "error"
            | "stream_retry"
            | "compaction_start"
            | "compaction_progress"
            | "compaction_end"
            | "queue_update"
    )
}

fn is_known_frame_kind(kind: &str) -> bool {
    matches!(
        kind,
        "event" | "entries" | "state" | "caught_up" | "list" | "error" | "reset" | "heartbeat"
    )
}
