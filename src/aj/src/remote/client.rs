//! The HTTP client for the remote-control protocol.
//!
//! One [`RemoteClient`] is one connection's worth of surface: the reads, the
//! commands, and [`RemoteClient::events`] for the stream. It decodes the
//! host's `{code, message}` bodies into a typed [`RemoteError`], so a caller
//! can tell a refusal (a 409 the user should see) from a transport failure (a
//! reconnect).
//!
//! The stream side is deliberately thin: [`RemoteEvents`] yields frames and
//! nothing else, either decoded to [`Frame`] for an endpoint client or as
//! [`aj_wire::DecodedFrame`] for a gateway, which has to forward the kinds it
//! does not know. Cursors, epochs and reconciliation are the fold's business
//! ([`aj_app::client::ThreadClient`]), which is what keeps the local and the
//! remote client one implementation.

use std::collections::BTreeMap;
use std::pin::Pin;
use std::time::Duration;

use aj_agent::events::AgentId;
use aj_agent::tool::TaskId;
use aj_app::host::{AttachRequest, CommandOutcome, ListFrames};
use aj_session::ThreadId;
use aj_wire::{
    AccountList, AccountRequest, ArchiveRequest, CancelRequest, CompactRequest,
    CreateSessionRequest, DecodedFrame, EnvRequest, Frame, Hello, KillAgentRequest,
    PROTOCOL_VERSION, PromptRequest, QueueOperation, QueueOutcome, QueueRequest, SessionCreated,
    SessionList, SettingsRequest, SteerRequest, TagRequest,
};
use eventsource_stream::{EventStreamError, Eventsource};
use futures::{Stream, StreamExt};
use reqwest::StatusCode;
use serde::Serialize;
use serde::de::DeserializeOwned;

/// How long a read, a command, or the opening of the event stream may take
/// before it is abandoned.
///
/// For the stream this bounds the response *head* only. The body stays open
/// for as long as the client is attached, and silence is what a dead stream
/// looks like once it is open (see [`RemoteEvents`]).
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// How long establishing a connection may take, for every request this client
/// makes.
///
/// A control port sits on loopback or on a tailnet, so a connect that takes
/// longer than this is a peer that is not there. Bounding it separately is
/// what keeps a black-holed address from burning a caller's whole request
/// budget before the request is even sent.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a stream may be silent before it counts as dead.
///
/// The host heartbeats every 30 seconds, so two missed heartbeats is the
/// signal. The caller reconnects with backoff.
pub(crate) const SILENCE: Duration = Duration::from_secs(60);

/// Why a remote call did not answer what was asked.
#[derive(Debug, thiserror::Error)]
pub(crate) enum RemoteError {
    #[error("invalid base url {url:?}: {reason}")]
    InvalidUrl { url: String, reason: String },
    #[error("could not reach the host: {0}")]
    Transport(#[source] reqwest::Error),
    /// The host refused. `code` is the protocol's stable token when the body
    /// carried one, which is what a caller branches on.
    ///
    /// `body` is that body as it arrived, because a gateway re-emits a refusal it
    /// did not author and every field of it is the host's to keep. `code` and
    /// `message` are the two fields this protocol names inside it, read out for
    /// callers that branch on or display the failure.
    #[error("the host answered {status}: {message}")]
    Status {
        status: StatusCode,
        code: Option<String>,
        /// The host's own sentence: its envelope's `message`, or the whole body
        /// when the body was no envelope at all.
        message: String,
        body: String,
    },
    #[error("the host sent something this build cannot read: {0}")]
    Decode(#[source] serde_json::Error),
    #[error("could not encode the request: {0}")]
    Encode(#[source] serde_json::Error),
    #[error("the connection failed: {0}")]
    Stream(String),
    #[error("the host sent nothing for {0:?}")]
    Silent(Duration),
    #[error(
        "the host speaks protocol {found}, this build speaks {expected}: upgrade the older side"
    )]
    Protocol { found: u32, expected: u32 },
}

impl From<reqwest::Error> for RemoteError {
    fn from(error: reqwest::Error) -> Self {
        // Transport failures reach UI notices and gateway responses. The URL
        // may carry credentials, while its removal retains the failure kind.
        Self::Transport(error.without_url())
    }
}

impl RemoteError {
    /// The HTTP status behind a refusal, `None` for a transport or decode
    /// failure.
    pub(crate) fn status(&self) -> Option<StatusCode> {
        match self {
            Self::Status { status, .. } => Some(*status),
            _ => None,
        }
    }

    /// The protocol's error code behind a refusal, when the host sent one.
    pub(crate) fn code(&self) -> Option<&str> {
        match self {
            Self::Status { code, .. } => code.as_deref(),
            _ => None,
        }
    }
}

/// One mutation, as a client names it.
///
/// The variants are the wire request types, so this enum only decides which
/// route a body goes to. That keeps the client honest about the protocol:
/// there is no client-side vocabulary that the wire does not have.
#[derive(Clone, Debug)]
pub(crate) enum RemoteCommand {
    Goal(aj_wire::GoalRequest),
    Prompt(PromptRequest),
    Steer(SteerRequest),
    Cancel(CancelRequest),
    KillAgent(KillAgentRequest),
    Queue(QueueRequest),
    Compact(CompactRequest),
    Settings(SettingsRequest),
    Env(EnvRequest),
    Account(AccountRequest),
    Tag(TagRequest),
    Archive(ArchiveRequest),
    KillTask(TaskId),
    Continue,
}

impl RemoteCommand {
    /// The route under `/v1/sessions/{id}/`.
    pub(super) fn route(&self) -> String {
        match self {
            Self::Goal(_) => "goal".to_string(),
            Self::Prompt(_) => "prompt".to_string(),
            Self::Steer(_) => "steer".to_string(),
            Self::KillAgent(_) => "kill-agent".to_string(),
            Self::Cancel(_) => "cancel".to_string(),
            Self::Queue(_) => "queue".to_string(),
            Self::Compact(_) => "compact".to_string(),
            Self::Env(_) => "env".to_string(),
            Self::Account(_) => "account".to_string(),
            Self::Settings(_) => "settings".to_string(),
            Self::Tag(_) => "draft/tag".to_string(),
            Self::Archive(_) => "archive".to_string(),
            Self::KillTask(task) => format!("tasks/{task}/kill"),
            Self::Continue => "continue".to_string(),
        }
    }

    pub(super) fn body(&self) -> Result<Vec<u8>, RemoteError> {
        match self {
            Self::Goal(request) => encode(request),
            Self::Prompt(request) => encode(request),
            Self::Steer(request) => encode(request),
            Self::KillAgent(request) => encode(request),
            Self::Cancel(request) => encode(request),
            Self::Queue(request) => encode(request),
            Self::Compact(request) => encode(request),
            Self::Env(request) => encode(request),
            Self::Account(request) => encode(request),
            Self::Settings(request) => encode(request),
            Self::Tag(request) => encode(request),
            Self::Archive(request) => encode(request),
            Self::KillTask(_) | Self::Continue => Ok(b"{}".to_vec()),
        }
    }

    /// Whether this command answers with the text it withdrew.
    fn withdraws(&self) -> bool {
        matches!(
            self,
            Self::Queue(QueueRequest {
                op: QueueOperation::Remove,
                ..
            })
        )
    }
}

fn thread_route(session: &str, resource: &str, thread: Option<ThreadId>) -> String {
    let query = thread.map(|id| format!("?thread={id}")).unwrap_or_default();
    format!("/v1/sessions/{session}/{resource}{query}")
}

fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>, RemoteError> {
    serde_json::to_vec(value).map_err(RemoteError::Encode)
}

/// Parse both explicit thread attachments and legacy session opens. One
/// parser is shared by host and gateway so neither loses part of an address.
pub(crate) fn parse_attachments(params: &[(String, String)]) -> Result<Vec<AttachRequest>, String> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Explicit {
        session: String,
        thread: ThreadId,
        #[serde(default)]
        cursor: Option<aj_wire::Cursor>,
    }
    let mut requests = Vec::new();
    for (key, value) in params {
        match key.as_str() {
            "attach" => {
                let request: Explicit = serde_json::from_str(value)
                    .map_err(|error| format!("invalid thread attachment: {error}"))?;
                if request.thread.is_nil() {
                    return Err("thread must name a stored user thread".into());
                }
                requests.push(AttachRequest {
                    session: request.session,
                    thread: Some(request.thread),
                    cursor: request.cursor,
                });
            }
            "session" => {
                let (session, cursor) = match value.split_once('@') {
                    Some((session, cursor)) => (
                        session,
                        Some(cursor.parse().map_err(|error| {
                            format!("invalid cursor in session={value:?}: {error}")
                        })?),
                    ),
                    None => (value.as_str(), None),
                };
                requests.push(AttachRequest {
                    session: session.to_owned(),
                    thread: None,
                    cursor,
                });
            }
            _ => {}
        }
    }
    AttachRequest::validate_set(&requests)?;
    Ok(requests)
}

/// A client against one host or gateway.
#[derive(Clone)]
pub(crate) struct RemoteClient {
    /// The base URL with no trailing slash, so every route is `{base}/v1/...`.
    base: String,
    http: reqwest::Client,
    silence: Duration,
    /// How long the event stream's response head may take to arrive.
    open_timeout: Duration,
}

impl RemoteClient {
    /// A client against `base`, which must be an absolute http(s) URL.
    pub(crate) fn new(base: &str) -> Result<Self, RemoteError> {
        Self::build(base, None)
    }

    /// A reusable transport for typed requests and event streams. Deadlines
    /// belong to individual requests, stream opening and stream silence, so
    /// this transport has no total or read timeout.
    pub(crate) fn http_transport() -> Result<reqwest::Client, reqwest::Error> {
        reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .build()
    }

    /// Bind an address to a shared transport built by [`Self::http_transport`].
    /// Do not supply a bounded proxy client or endpoint-specific default auth.
    pub(crate) fn with_http(base: &str, http: reqwest::Client) -> Result<Self, RemoteError> {
        Self::build(base, Some(http))
    }

    fn build(base: &str, http: Option<reqwest::Client>) -> Result<Self, RemoteError> {
        let url = reqwest::Url::parse(base).map_err(|err| RemoteError::InvalidUrl {
            url: base.to_string(),
            reason: err.to_string(),
        })?;
        if !matches!(url.scheme(), "http" | "https") || url.host().is_none() {
            return Err(RemoteError::InvalidUrl {
                url: base.to_string(),
                reason: "expected an absolute http or https URL".to_string(),
            });
        }
        let http = match http {
            Some(http) => http,
            None => Self::http_transport()?,
        };
        Ok(Self {
            base: base.trim_end_matches('/').to_string(),
            http,
            silence: SILENCE,
            open_timeout: REQUEST_TIMEOUT,
        })
    }

    /// How long a stream this client opens may be silent before it counts as
    /// dead. Two missed heartbeats by default.
    pub(crate) fn with_silence(mut self, silence: Duration) -> Self {
        self.silence = silence;
        self
    }

    /// How long opening a stream may take before it is abandoned.
    pub(crate) fn with_open_timeout(mut self, open_timeout: Duration) -> Self {
        self.open_timeout = open_timeout;
        self
    }

    /// The base URL this client dials.
    pub(crate) fn base(&self) -> &str {
        &self.base
    }

    /// The reachability and identity probe, which also settles version skew.
    ///
    /// A protocol mismatch fails here rather than later on a frame nobody can
    /// read: the integer only moves on a breaking change.
    pub(crate) async fn hello(&self) -> Result<Hello, RemoteError> {
        let hello: Hello = self.get("/v1/hello").await?;
        check_protocol(&hello)?;
        Ok(hello)
    }

    pub(crate) async fn sessions(&self) -> Result<SessionList, RemoteError> {
        self.get("/v1/sessions").await
    }

    /// Create a session, answering its id and whatever the host could not
    /// apply to it (see [`SessionCreated::incomplete`]).
    pub(crate) async fn create_session(
        &self,
        request: CreateSessionRequest,
    ) -> Result<SessionCreated, RemoteError> {
        let response = self.post("/v1/sessions", encode(&request)?).await?;
        decode(response).await
    }

    pub(crate) async fn open_target(
        &self,
        session: &str,
        thread: Option<ThreadId>,
    ) -> Result<Option<ThreadId>, RemoteError> {
        let response = self
            .post(
                &format!("/v1/sessions/{session}/open"),
                encode(&aj_wire::OpenTargetRequest { thread })?,
            )
            .await?;
        let target: aj_wire::OpenTargetResponse = decode(response).await?;
        if target.thread.is_some_and(|id| id.is_nil())
            || (thread.is_some() && target.thread != thread)
        {
            return Err(RemoteError::Decode(serde::de::Error::custom(
                "the host returned an invalid or different thread address",
            )));
        }
        Ok(target.thread)
    }

    pub(crate) async fn models(
        &self,
        session: &str,
    ) -> Result<Vec<aj_models::registry::ModelInfo>, RemoteError> {
        self.get(&format!("/v1/sessions/{session}/models")).await
    }

    pub(crate) async fn config(
        &self,
        session: &str,
        thread: Option<ThreadId>,
    ) -> Result<aj_wire::HostConfig, RemoteError> {
        self.get(&thread_route(session, "config", thread)).await
    }

    pub(crate) async fn edit_config(
        &self,
        session: &str,
        thread: Option<ThreadId>,
        edit: aj_wire::ConfigEdit,
    ) -> Result<(), RemoteError> {
        self.post(&thread_route(session, "config", thread), encode(&edit)?)
            .await
            .map(|_| ())
    }

    pub(crate) async fn skills(
        &self,
        session: &str,
        thread: Option<ThreadId>,
    ) -> Result<Vec<aj_wire::SkillInfo>, RemoteError> {
        self.get(&thread_route(session, "skills", thread)).await
    }

    pub(crate) async fn toggle_skill(
        &self,
        session: &str,
        thread: Option<ThreadId>,
        toggle: aj_wire::SkillToggle,
    ) -> Result<(), RemoteError> {
        self.post(&thread_route(session, "skills", thread), encode(&toggle)?)
            .await
            .map(|_| ())
    }

    pub(crate) async fn task_output(
        &self,
        session: &str,
        thread: Option<ThreadId>,
        task: TaskId,
        offset: u64,
    ) -> Result<aj_wire::TaskOutput, RemoteError> {
        let target = thread.map_or_else(String::new, |id| format!("/threads/{id}"));
        self.get(&format!(
            "/v1/sessions/{session}{target}/tasks/{task}/output?offset={offset}"
        ))
        .await
    }

    pub(crate) async fn environment(
        &self,
        session: &str,
    ) -> Result<BTreeMap<String, String>, RemoteError> {
        self.get(&format!("/v1/sessions/{session}/env")).await
    }

    pub(crate) async fn thread_listing(
        &self,
        attached: &[String],
    ) -> Result<aj_wire::ThreadListing, RemoteError> {
        let query: Vec<(&str, &str)> = attached
            .iter()
            .map(|id| ("attached", id.as_str()))
            .collect();
        // Like prompt history, leave room for a gateway's bounded upstream reads
        // to return partial results before this client gives up.
        let response = self
            .http
            .get(format!("{}/v1/threads", self.base))
            .query(&query)
            .timeout(REQUEST_TIMEOUT * 2)
            .send()
            .await?;
        decode(refusal(response).await?).await
    }

    pub(crate) async fn history(
        &self,
        session: &str,
        agent: AgentId,
        before: u64,
        limit: u64,
    ) -> Result<aj_wire::HistoryPage, RemoteError> {
        let agent = match agent {
            AgentId::Main => String::new(),
            AgentId::Sub(n) => format!("&agent={n}"),
        };
        self.get(&format!(
            "/v1/sessions/{session}/history?before={before}&limit={limit}{agent}"
        ))
        .await
    }

    pub(crate) async fn export_html(
        &self,
        session: &str,
        thread: Option<ThreadId>,
    ) -> Result<aj_wire::SessionExport, RemoteError> {
        self.get(&thread_route(session, "export", thread)).await
    }

    /// Publish replacement snapshots until the host explicitly completes the
    /// read. Dropping this future closes the response body and its upstream work.
    pub(crate) async fn stream_prompt_history(
        &self,
        session: Option<&str>,
        updates: tokio::sync::watch::Sender<aj_wire::PromptHistory>,
    ) -> Result<aj_wire::PromptHistory, RemoteError> {
        let path = match session {
            Some(session) => format!("/v1/sessions/{session}/prompt-history/stream"),
            None => "/v1/prompt-history/stream".to_string(),
        };
        let response = self
            .http
            .get(format!("{}{path}", self.base))
            .timeout(REQUEST_TIMEOUT * 2)
            .send()
            .await?;
        let mut events = refusal(response).await?.bytes_stream().eventsource();
        while let Some(event) = events.next().await {
            let event = event.map_err(|error| match error {
                EventStreamError::Transport(error) => RemoteError::from(error),
                error => RemoteError::Stream(error.to_string()),
            })?;
            match event.event.as_str() {
                "snapshot" | "complete" => {
                    let history: aj_wire::PromptHistory =
                        serde_json::from_str(&event.data).map_err(RemoteError::Decode)?;
                    updates.send_if_modified(|current| {
                        if *current == history {
                            return false;
                        }
                        *current = history.clone();
                        true
                    });
                    if event.event == "complete" {
                        return Ok(history);
                    }
                }
                "error" => {
                    let error: aj_wire::ErrorResponse =
                        serde_json::from_str(&event.data).map_err(RemoteError::Decode)?;
                    return Err(RemoteError::Stream(format!(
                        "{}: {}",
                        error.code, error.message
                    )));
                }
                _ => {}
            }
        }
        Err(RemoteError::Stream(
            "prompt history ended before completion".to_string(),
        ))
    }

    pub(crate) async fn provider_usage(
        &self,
        session: &str,
    ) -> Result<aj_wire::ProviderUsageReport, RemoteError> {
        self.get(&format!("/v1/sessions/{session}/usage")).await
    }

    pub(crate) async fn reset_provider_usage(
        &self,
        session: &str,
        request: &aj_wire::UsageResetRequest,
    ) -> Result<aj_wire::UsageResetResponse, RemoteError> {
        let response = self
            .post(
                &format!("/v1/sessions/{session}/usage/reset"),
                encode(request)?,
            )
            .await?;
        decode(response).await
    }

    pub(crate) async fn credential_overview(
        &self,
        session: &str,
    ) -> Result<aj_wire::CredentialOverview, RemoteError> {
        self.get(&format!("/v1/sessions/{session}/credentials"))
            .await
    }

    /// A transport failure after the request left is an uncertain write: the
    /// caller reports that rather than retrying.
    pub(crate) async fn mutate_credentials(
        &self,
        session: &str,
        mutation: &aj_wire::CredentialMutation,
    ) -> Result<aj_wire::CredentialOutcome, RemoteError> {
        let response = self
            .post(
                &format!("/v1/sessions/{session}/credentials"),
                encode(mutation)?,
            )
            .await?;
        decode(response).await
    }

    pub(crate) async fn session_info(
        &self,
        session: &str,
    ) -> Result<aj_wire::SessionInfo, RemoteError> {
        self.get(&format!("/v1/sessions/{session}/info")).await
    }

    pub(crate) async fn accounts(
        &self,
        session: &str,
        provider: Option<&str>,
    ) -> Result<AccountList, RemoteError> {
        let response = self
            .http
            .get(format!("{}/v1/sessions/{session}/accounts", self.base))
            .query(
                &provider
                    .map(|provider| ("provider", provider))
                    .into_iter()
                    .collect::<Vec<_>>(),
            )
            .timeout(REQUEST_TIMEOUT)
            .send()
            .await?;
        decode(refusal(response).await?).await
    }

    /// Execute a command, decoding withdrawn text for a queue removal.
    pub(crate) async fn command(
        &self,
        session: &str,
        command: &RemoteCommand,
    ) -> Result<CommandOutcome, RemoteError> {
        let path = format!("/v1/sessions/{session}/{}", command.route());
        let response = self.post(&path, command.body()?).await?;
        Self::command_response(command, response).await
    }

    async fn command_response(
        command: &RemoteCommand,
        response: reqwest::Response,
    ) -> Result<CommandOutcome, RemoteError> {
        if matches!(command, RemoteCommand::Goal(_)) {
            let outcome: aj_wire::GoalOutcome = decode(response).await?;
            return Ok(CommandOutcome::Goal(outcome.goal));
        }
        if !command.withdraws() {
            let body = response.bytes().await?;
            let acceptance = if body.is_empty() {
                aj_wire::CommandAcceptance::default()
            } else {
                serde_json::from_slice::<aj_wire::CommandAcceptance>(&body)
                    .map_err(RemoteError::Decode)?
            };
            return Ok(match (acceptance.incomplete, acceptance.confirmation) {
                (Some(incomplete), _) => CommandOutcome::Incomplete(incomplete),
                (None, Some(confirmation)) => CommandOutcome::Confirmed(confirmation),
                (None, None) => CommandOutcome::Accepted,
            });
        }
        let outcome: QueueOutcome = decode(response).await?;
        Ok(CommandOutcome::Withdrawn(outcome.text))
    }

    pub(crate) async fn thread_command(
        &self,
        address: &aj_wire::ThreadAddress,
        command: &RemoteCommand,
    ) -> Result<CommandOutcome, RemoteError> {
        let route = if matches!(command, RemoteCommand::Tag(_)) {
            "tag".to_owned()
        } else {
            command.route()
        };
        let path = format!(
            "/v1/sessions/{}/threads/{}/{route}",
            address.session, address.thread,
        );
        let response = self.post(&path, command.body()?).await?;
        Self::command_response(command, response).await
    }

    pub(crate) async fn delete(
        &self,
        session: &str,
        thread: Option<ThreadId>,
        confirm: Option<&aj_wire::Deletion>,
    ) -> Result<aj_wire::Deletion, RemoteError> {
        // A session supplied on the command line must not change the route.
        if matches!(session, "" | "." | "..")
            || session.contains(['/', '\\', '%', '?', '#'])
            || session.contains(char::is_control)
        {
            return Err(RemoteError::InvalidUrl {
                url: session.to_owned(),
                reason: "expected a session ID".into(),
            });
        }
        let path = match thread {
            Some(id) => format!("/v1/sessions/{session}/threads/{id}/delete"),
            None => format!("/v1/sessions/{session}/delete"),
        };
        let request = aj_wire::DeleteRequest {
            confirm: confirm.cloned(),
        };
        decode(self.post(&path, encode(&request)?).await?).await
    }

    pub(crate) async fn fork(
        &self,
        address: &aj_wire::ThreadAddress,
        request: &aj_wire::ForkRequest,
    ) -> Result<aj_wire::ThreadCreated, RemoteError> {
        let path = format!(
            "/v1/sessions/{}/threads/{}/fork",
            address.session, address.thread
        );
        decode(self.post(&path, encode(request)?).await?).await
    }

    pub(crate) async fn thread_environment(
        &self,
        address: &aj_wire::ThreadAddress,
    ) -> Result<std::collections::BTreeMap<String, String>, RemoteError> {
        self.get(&format!(
            "/v1/sessions/{}/threads/{}/env",
            address.session, address.thread
        ))
        .await
    }

    pub(crate) async fn thread_accounts(
        &self,
        address: &aj_wire::ThreadAddress,
        provider: Option<&str>,
    ) -> Result<AccountList, RemoteError> {
        let response = self
            .http
            .get(format!(
                "{}/v1/sessions/{}/threads/{}/accounts",
                self.base, address.session, address.thread
            ))
            .query(
                &provider
                    .map(|provider| ("provider", provider))
                    .into_iter()
                    .collect::<Vec<_>>(),
            )
            .timeout(REQUEST_TIMEOUT)
            .send()
            .await?;
        decode(refusal(response).await?).await
    }

    pub(crate) async fn thread_session_info(
        &self,
        address: &aj_wire::ThreadAddress,
    ) -> Result<aj_wire::SessionInfo, RemoteError> {
        self.get(&format!(
            "/v1/sessions/{}/threads/{}/info",
            address.session, address.thread
        ))
        .await
    }

    pub(crate) async fn thread_history(
        &self,
        address: &aj_wire::ThreadAddress,
        agent: AgentId,
        before: u64,
        limit: u64,
    ) -> Result<aj_wire::HistoryPage, RemoteError> {
        let mut path = format!(
            "/v1/sessions/{}/threads/{}/history?before={before}&limit={limit}",
            address.session, address.thread
        );
        if let AgentId::Sub(n) = agent {
            path.push_str(&format!("&agent={n}"));
        }
        self.get(&path).await
    }

    /// Open the event stream, attaching every session in `attach` with the
    /// cursor it offers.
    ///
    /// An attach the host refuses is an error here, before the stream opens,
    /// so a caller never has to look for a failure among the frames.
    pub(crate) async fn events(
        &self,
        attach: &[AttachRequest],
    ) -> Result<RemoteEvents, RemoteError> {
        self.events_with(attach, ListFrames::Included).await
    }

    /// [`Self::events`], choosing whether the stream carries `list` frames.
    pub(crate) async fn events_with(
        &self,
        attach: &[AttachRequest],
        list: ListFrames,
    ) -> Result<RemoteEvents, RemoteError> {
        let mut query: Vec<(&str, String)> = attach
            .iter()
            .map(|request| {
                if let Some(thread) = request.thread {
                    return ("attach", serde_json::json!({ "session": request.session, "thread": thread, "cursor": request.cursor }).to_string());
                }
                let value = match &request.cursor {
                    Some(cursor) => format!("{}@{cursor}", request.session),
                    None => request.session.clone(),
                };
                ("session", value)
            })
            .collect();
        if list == ListFrames::Omitted {
            query.push(("list", "none".to_string()));
        }
        // The request-level timeout would cover the body too, and this body is
        // open for as long as the client is attached, so the head is bounded
        // here instead. An open that never answers is a peer this client has
        // to give up on, silence on an open stream is what `RemoteEvents`
        // notices.
        let send = self
            .http
            .get(format!("{}/v1/events", self.base))
            .query(&query)
            .send();
        let response = match tokio::time::timeout(self.open_timeout, send).await {
            Ok(response) => response?,
            Err(_) => {
                return Err(RemoteError::Stream(format!(
                    "the host did not answer the stream request within {:?}",
                    self.open_timeout
                )));
            }
        };
        let response = refusal(response).await?;
        Ok(RemoteEvents::new(response, self.silence))
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T, RemoteError> {
        let response = self
            .http
            .get(format!("{}{path}", self.base))
            .timeout(REQUEST_TIMEOUT)
            .send()
            .await?;
        decode(refusal(response).await?).await
    }

    async fn post(&self, path: &str, body: Vec<u8>) -> Result<reqwest::Response, RemoteError> {
        let response = self
            .http
            .post(format!("{}{path}", self.base))
            .timeout(REQUEST_TIMEOUT)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body)
            .send()
            .await?;
        refusal(response).await
    }
}

/// Whether `hello` names a protocol this build speaks.
fn check_protocol(hello: &Hello) -> Result<(), RemoteError> {
    if hello.protocol == PROTOCOL_VERSION {
        return Ok(());
    }
    Err(RemoteError::Protocol {
        found: hello.protocol,
        expected: PROTOCOL_VERSION,
    })
}

/// Turn a non-2xx response into a typed refusal, preserving the status, the
/// protocol's code and the body it all arrived in.
async fn refusal(response: reqwest::Response) -> Result<reqwest::Response, RemoteError> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let body = response.text().await.unwrap_or_default();
    // Both fields are read on their own, because an envelope carrying only a
    // `message` is a complete error and an unknown `code` renders as its
    // message verbatim. A proxy, or a status the framework answers itself
    // (405), sends no envelope at all, and then the raw text stands in: pasting a
    // whole JSON body into `message` would show a user a blob instead of the
    // sentence the peer wrote.
    let envelope = serde_json::from_str::<Envelope>(&body).ok();
    let code = envelope.as_ref().and_then(|envelope| envelope.code.clone());
    let message = envelope
        .and_then(|envelope| envelope.message)
        .unwrap_or_else(|| {
            if body.trim().is_empty() {
                status.to_string()
            } else {
                body.clone()
            }
        });
    Err(RemoteError::Status {
        status,
        code,
        message,
        body,
    })
}

/// A refusal's body read for the two fields this protocol names, each optional.
#[derive(serde::Deserialize)]
struct Envelope {
    code: Option<String>,
    message: Option<String>,
}

async fn decode<T: DeserializeOwned>(response: reqwest::Response) -> Result<T, RemoteError> {
    let body = response.bytes().await?;
    serde_json::from_slice(&body).map_err(RemoteError::Decode)
}

/// The frames of one open stream.
///
/// Dropping this closes the connection, which is what deregisters the
/// subscriber on the host.
pub(crate) struct RemoteEvents {
    events: Pin<Box<dyn Stream<Item = Result<eventsource_stream::Event, StreamError>> + Send>>,
    /// How long silence is tolerated before the stream counts as dead.
    silence: Duration,
    /// When the current silence becomes fatal.
    ///
    /// It moves forward on every frame received and never on a call to
    /// [`Self::recv`], which is what makes the deadline survive that future's
    /// cancellation: a caller polling from a `select!` arm, or dropping a
    /// fresh `recv` future every loop iteration, still declares a wedged host
    /// dead on time.
    deadline: tokio::time::Instant,
    /// Set once the stream failed or ended, so a caller polling on cannot
    /// read past the failure it was already told about.
    done: bool,
}

type StreamError = EventStreamError<reqwest::Error>;

impl RemoteEvents {
    fn new(response: reqwest::Response, silence: Duration) -> Self {
        Self {
            events: Box::pin(response.bytes_stream().eventsource()),
            silence,
            deadline: tokio::time::Instant::now() + silence,
            done: false,
        }
    }

    /// A stream of frames already decoded off the wire, for a test that needs a
    /// drain to see them.
    ///
    /// The frames are handed over as an in-memory stream, so every poll of this
    /// makes progress. Over a connection they arrive through a task that
    /// forwards chunks between a caller's polls, which is why a test cannot
    /// assert that a non-blocking drain sees a frame the peer has written:
    /// whether it does is a scheduling question. Frames a drive loop must fold
    /// are pinned against this, and what the real transport is asserted on is
    /// the outcome either way.
    #[cfg(test)]
    pub(crate) fn scripted(frames: Vec<String>, silence: Duration) -> Self {
        let events = frames.into_iter().map(|data| {
            Ok(eventsource_stream::Event {
                event: "message".to_string(),
                data,
                id: String::new(),
                retry: None,
            })
        });
        Self {
            events: Box::pin(futures::stream::iter(events)),
            silence,
            deadline: tokio::time::Instant::now() + silence,
            done: false,
        }
    }

    /// The next frame, `None` once the stream ended.
    ///
    /// An unknown frame kind is skipped: an endpoint client discards those.
    /// A gateway, which forwards them, reads
    /// [`Self::recv_decoded`] instead. A malformed known frame is an error and
    /// ends the stream, because a reliable frame this client cannot apply
    /// leaves its state incomplete, and a reconnect with a cursor is the
    /// recovery.
    pub(crate) async fn recv(&mut self) -> Option<Result<Frame, RemoteError>> {
        loop {
            match self.recv_decoded().await? {
                Ok(DecodedFrame::Known(frame)) => return Some(Ok(frame.into_value())),
                Ok(DecodedFrame::Unknown { kind, .. }) => {
                    tracing::debug!("discarding a frame of unknown kind {kind:?}");
                }
                Err(err) => return Some(Err(err)),
            }
        }
    }

    /// The next frame in decoded form, `None` once the stream ended.
    ///
    /// A kind this build does not know arrives as [`DecodedFrame::Unknown`]
    /// with its JSON retained, which is what a gateway forwards. A malformed
    /// *known* frame is still an error: a frame whose kind we
    /// recognize and whose payload we cannot read is a peer we have stopped
    /// understanding, not an additive change.
    pub(crate) async fn recv_decoded(&mut self) -> Option<Result<DecodedFrame, RemoteError>> {
        if self.done {
            return None;
        }
        let next = match tokio::time::timeout_at(self.deadline, self.events.next()).await {
            Ok(next) => next,
            Err(_) => {
                let silence = self.silence;
                return Some(self.fail(RemoteError::Silent(silence)));
            }
        };
        // Any byte the host sent is evidence it is alive, a heartbeat and a
        // frame kind this build cannot read included.
        self.deadline = tokio::time::Instant::now() + self.silence;
        match next {
            None => {
                self.done = true;
                None
            }
            Some(Err(err)) => Some(self.fail(RemoteError::Stream(err.to_string()))),
            Some(Ok(event)) => Some(match serde_json::from_str::<DecodedFrame>(&event.data) {
                Ok(frame) => Ok(frame),
                Err(err) => self.fail(RemoteError::Decode(err)),
            }),
        }
    }

    fn fail<T>(&mut self, err: RemoteError) -> Result<T, RemoteError> {
        self.done = true;
        Err(err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_status_refusal_preserves_its_raw_transport_diagnostic() {
        let err = RemoteError::Status {
            status: StatusCode::CONFLICT,
            code: Some("locked".to_string()),
            message: "held by another writer".to_string(),
            body: r#"{"code":"locked","message":"held by another writer"}"#.to_string(),
        };

        assert_eq!(
            err.to_string(),
            "the host answered 409 Conflict: held by another writer"
        );
    }

    /// Codes arrive error by error, an envelope with only a `message` is a
    /// complete error, and an unknown code renders as its message verbatim.
    /// So both fields are read on their own, and a body that is no envelope at
    /// all is the only case where the raw text is the best there is.
    #[tokio::test]
    async fn a_refusal_is_read_for_each_field_it_has() {
        for (body, expected_code, expected_message) in [
            (
                r#"{"code":"locked","message":"held by another writer"}"#,
                Some("locked"),
                "held by another writer",
            ),
            // The shape that reached a user as a JSON blob: the sentence is
            // there, and the envelope is complete without a code.
            (
                r#"{"message":"held by another writer","session":"s-1"}"#,
                None,
                "held by another writer",
            ),
            (
                r#"{"code":"locked"}"#,
                Some("locked"),
                r#"{"code":"locked"}"#,
            ),
            // Not an envelope: something in front of the host, or nothing at all.
            ("<html>bad gateway</html>", None, "<html>bad gateway</html>"),
            ("", None, "409 Conflict"),
        ] {
            let response = reqwest::Response::from(
                axum::http::Response::builder()
                    .status(StatusCode::CONFLICT)
                    .body(body.to_string())
                    .expect("a response"),
            );

            let err = refusal(response)
                .await
                .err()
                .unwrap_or_else(|| panic!("{body:?} is a refusal"));

            let RemoteError::Status {
                code,
                message,
                body: carried,
                ..
            } = &err
            else {
                panic!("{body:?} became {err:?}");
            };
            assert_eq!(code.as_deref(), expected_code, "{body:?}");
            assert_eq!(message, expected_message, "{body:?}");
            assert_eq!(
                carried, body,
                "the body travels whole, because a gateway re-emits a refusal it \
                 did not author",
            );
        }
    }
    #[test]
    fn explicit_attach_keeps_sibling_ids_and_cursors_together() {
        let first = ThreadId::from_u128(12);
        let second = ThreadId::from_u128(11);
        let params = vec![
            (
                "attach".into(),
                serde_json::json!({"session":"host:s", "thread":first, "cursor":null}).to_string(),
            ),
            (
                "attach".into(),
                serde_json::json!({"session":"host:s", "thread":second, "cursor":null}).to_string(),
            ),
            ("session".into(), "new-session".into()),
        ];
        let requests = super::parse_attachments(&params).unwrap();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0].session, "host:s");
        assert_eq!(requests[0].thread, Some(first));
        assert_eq!(requests[1].thread, Some(second));
        assert_eq!(requests[2].thread, None);
        for body in [
            serde_json::json!({"session":"s", "branch":11}),
            serde_json::json!({"session":"s", "branch":11, "thread":second}),
            serde_json::json!({"session":"s"}),
            serde_json::json!({"session":"s", "thread":null}),
            serde_json::json!({"session":"s", "thread":ThreadId::nil()}),
            serde_json::json!({"session":"s", "thread":11}),
            serde_json::json!({"session":"s", "thread":0}),
            serde_json::json!({"session":"s", "thread":-1}),
            serde_json::json!({"session":"s", "thread":1.5}),
            serde_json::json!({"session":"s", "thread":"11"}),
            serde_json::json!({"session":"s", "thread":9223372036854775808_u64}),
            serde_json::json!({"session":"s", "thread":first, "future":true}),
        ] {
            assert!(
                super::parse_attachments(&[("attach".into(), body.to_string())]).is_err(),
                "accepted {body}",
            );
        }
    }
}
