//! The HTTP transport over a [`SessionHost`].
//!
//! Commands are JSON POSTs, reads are GETs, and effects arrive on one SSE
//! stream per connection. The server owns no protocol state of its own: it
//! parses a request into a host call, serializes what the host answers, and
//! writes the host's frames out unchanged. Everything the protocol calls
//! correctness (seqs, epochs, attach atomicity, flow control) already lives
//! in the host, which is why this layer stays this thin.
//!
//! A model change travels as the (api, url, name) triple the host resolves
//! against its own catalog. Settings persistence targets the host's files,
//! while client presentation preferences never cross this transport.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use aj_agent::events::AgentId;
use aj_agent::tool::TaskId;
use aj_app::host::{
    AttachRequest, Attachment, Command, CommandOutcome, CreateError, HostError, ListFrames,
    QueueOp, SessionHost, SettingsAxis, SettingsChange,
};
use aj_app::session_setup::thinking_display_from_name;
use aj_conf::ConfigVerbosity;
use aj_models::{speed_from_name, thinking_config_from_name};
use aj_session::{ThreadId, normalize_tag};
use aj_wire::{
    AccountRequest, ArchiveRequest, CancelRequest, CompactRequest, CreateSessionRequest,
    EmptyRequest, EnvRequest, ErrorResponse, Frame, KillAgentRequest, PromptRequest,
    QueueOperation, QueueOutcome, QueueRequest, RequestBody, SessionCreated, SessionSettings,
    SettingsRequest, SteerRequest, TagRequest, decode_request,
};
use axum::body::Bytes;
use axum::extract::{
    ConnectInfo, FromRequest, FromRequestParts, MatchedPath, Path, Query, Request, State,
};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::sse::{Event, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router, middleware};
use futures::Stream;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::remote::identity::{IdentityError, IdentityGate};

/// How long a stream may be idle before a heartbeat frame goes out.
///
/// A real `heartbeat` frame rather than an SSE comment, because a client
/// reading decoded frames must be able to tell "the stream is alive" from
/// "the transport buffered something", and only a frame reaches its decoder.
const HEARTBEAT: Duration = Duration::from_secs(30);

/// How long an event stream holds off after writing a lossy frame.
///
/// A provider streams a reply as many small deltas, and every one becomes a
/// cumulative snapshot of the whole message so far. Written as they come, a
/// client that keeps up receives every snapshot, and the bytes grow with the
/// square of the reply's length. Holding the writer this long lets newer
/// snapshots replace the queued one. Queued reliable frames flush their prefix
/// without further pacing. The window bounds the added pacing delay for a
/// reliable frame while keeping streaming updates visually continuous.
const LOSSY_PACE: Duration = Duration::from_millis(50);

/// How long [`RemoteServer::shutdown`] waits for in-flight streams.
///
/// An attached stream ends when the host closes it, so the ordinary teardown
/// is host first, server second. This bound only exists so a client that is
/// still attached cannot wedge the process.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

/// Why a server could not be started.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ServerError {
    /// The identity gate refuses to serve this address at all: a non-loopback
    /// bind in `local` mode fails to start rather than serving unauthenticated.
    #[error(transparent)]
    Identity(#[from] IdentityError),
    #[error("could not bind {addr}: {source}")]
    Bind {
        addr: SocketAddr,
        #[source]
        source: std::io::Error,
    },
}

struct ServerState {
    host: SessionHost,
    gate: IdentityGate,
    /// How long a stream may be idle before a heartbeat frame. Carried here
    /// rather than read from [`HEARTBEAT`] at the write site so a test can
    /// watch the behavior without a thirty-second wait.
    heartbeat: Duration,
}

/// One bound control port serving the protocol over HTTP.
pub(crate) struct RemoteServer {
    addr: SocketAddr,
    shutdown: CancellationToken,
    serving: JoinHandle<()>,
}

impl RemoteServer {
    /// Bind `addr` and start serving `host` behind `gate`.
    ///
    /// The gate validates the address before the socket exists, so a `local`
    /// gate on a public address refuses to start rather than serving
    /// unauthenticated. Returning means the listener is accepting, so a
    /// caller may dial [`Self::url`] immediately.
    pub(crate) async fn bind(
        host: SessionHost,
        addr: SocketAddr,
        gate: IdentityGate,
    ) -> Result<Self, ServerError> {
        Self::bind_with(host, addr, gate, HEARTBEAT).await
    }

    /// [`Self::bind`] with the heartbeat interval named, so a test can watch
    /// an idle stream without a thirty-second wait.
    pub(crate) async fn bind_with(
        host: SessionHost,
        addr: SocketAddr,
        gate: IdentityGate,
        heartbeat: Duration,
    ) -> Result<Self, ServerError> {
        gate.validate_bind(addr)?;
        let listener = TcpListener::bind(addr)
            .await
            .map_err(|source| ServerError::Bind { addr, source })?;
        let local = listener
            .local_addr()
            .map_err(|source| ServerError::Bind { addr, source })?;
        let state = Arc::new(ServerState {
            host,
            gate,
            heartbeat,
        });
        let app = router(Arc::clone(&state));
        let shutdown = CancellationToken::new();
        let serving = tokio::spawn({
            let shutdown = shutdown.clone();
            async move {
                let served = axum::serve(
                    listener,
                    app.into_make_service_with_connect_info::<SocketAddr>(),
                )
                .with_graceful_shutdown(async move { shutdown.cancelled().await });
                if let Err(err) = served.await {
                    tracing::warn!("the control port stopped serving: {err}");
                }
            }
        });
        Ok(Self {
            addr: local,
            shutdown,
            serving,
        })
    }

    /// The address actually bound, which resolves a port-zero request.
    pub(crate) fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// The base URL a client dials.
    pub(crate) fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    /// Stop accepting new connections without waiting for open streams.
    pub(crate) fn stop_accepting(&self) {
        self.shutdown.cancel();
    }

    /// Let in-flight streams finish after the host has closed attachments.
    ///
    /// Call [`Self::stop_accepting`] before host teardown, then call this after
    /// the host closes its fanout. An attached stream ends on that close, so
    /// healthy clients cost no server grace.
    pub(crate) async fn shutdown(self) {
        self.stop_accepting();
        let abort = self.serving.abort_handle();
        if tokio::time::timeout(SHUTDOWN_GRACE, self.serving)
            .await
            .is_err()
        {
            tracing::warn!("giving up on streams still open after {SHUTDOWN_GRACE:?}");
            abort.abort();
        }
    }
}

/// The protocol's routes.
fn router(state: Arc<ServerState>) -> Router {
    Router::new()
        .route("/v1/hello", get(hello))
        .route("/v1/events", get(events))
        .route("/v1/previews", get(session_previews))
        .route("/v1/sessions", get(sessions).post(create_session))
        .route("/v1/prompt-history/stream", get(all_prompt_history))
        .route(
            "/v1/sessions/{id}/prompt-history/stream",
            get(prompt_history),
        )
        .route("/v1/sessions/{id}/tasks/{task_id}/output", get(task_output))
        .route("/v1/sessions/{id}/tasks/{task_id}/kill", post(kill_task))
        .route("/v1/sessions/{id}/goal", post(goal_command))
        .route("/v1/sessions/{id}/queue", post(queue_command))
        .route("/v1/sessions/{id}/info", get(session_info))
        .route("/v1/sessions/{id}/export", get(export_html))
        .route("/v1/sessions/{id}/history", get(history))
        .route("/v1/sessions/{id}/usage", get(provider_usage))
        .route("/v1/sessions/{id}/usage/reset", post(reset_provider_usage))
        .route("/v1/sessions/{id}/env", get(environment).post(env_command))
        .route(
            "/v1/sessions/{id}/credentials",
            get(credential_overview).post(credential_command),
        )
        .route("/v1/sessions/{id}/accounts", get(accounts))
        .route("/v1/sessions/{id}/account", post(account))
        .route("/v1/sessions/{id}/prompt", post(prompt))
        .route("/v1/sessions/{id}/steer", post(steer))
        .route("/v1/sessions/{id}/cancel", post(cancel))
        .route("/v1/sessions/{id}/kill-agent", post(kill_agent))
        .route("/v1/sessions/{id}/compact", post(compact))
        .route("/v1/sessions/{id}/continue", post(continue_turn))
        .route("/v1/sessions/{id}/settings", post(settings))
        .route("/v1/sessions/{id}/models", get(models))
        .route("/v1/sessions/{id}/config", get(config).post(edit_config))
        .route("/v1/sessions/{id}/skills", get(skills).post(toggle_skill))
        .route("/v1/sessions/{id}/draft/tag", post(tag))
        .route("/v1/sessions/{id}/open", post(open_target))
        .route("/v1/sessions/{id}/archive", post(archive))
        .route("/v1/sessions/{id}/delete", post(delete))
        .route(
            "/v1/sessions/{id}/threads/{thread}/goal",
            post(goal_command),
        )
        .route(
            "/v1/sessions/{id}/threads/{thread}/queue",
            post(queue_command),
        )
        .route(
            "/v1/sessions/{id}/threads/{thread}/env",
            get(thread_environment).post(env_command),
        )
        .route("/v1/sessions/{id}/threads/{thread}/account", post(account))
        .route("/v1/sessions/{id}/threads/{thread}/prompt", post(prompt))
        .route("/v1/sessions/{id}/threads/{thread}/steer", post(steer))
        .route("/v1/sessions/{id}/threads/{thread}/cancel", post(cancel))
        .route(
            "/v1/sessions/{id}/threads/{thread}/kill-agent",
            post(kill_agent),
        )
        .route(
            "/v1/sessions/{id}/threads/{thread}/continue",
            post(continue_turn),
        )
        .route("/v1/sessions/{id}/threads/{thread}/compact", post(compact))
        .route(
            "/v1/sessions/{id}/threads/{thread}/settings",
            post(settings),
        )
        .route("/v1/sessions/{id}/threads/{thread}/tag", post(tag))
        .route("/v1/sessions/{id}/threads/{thread}/archive", post(archive))
        .route("/v1/sessions/{id}/threads/{thread}/delete", post(delete))
        .route("/v1/sessions/{id}/threads/{thread}/fork", post(fork_thread))
        .route(
            "/v1/sessions/{id}/threads/{thread}/tasks/{task_id}/output",
            get(task_output),
        )
        .route(
            "/v1/sessions/{id}/threads/{thread}/tasks/{task_id}/kill",
            post(kill_task),
        )
        .route(
            "/v1/sessions/{id}/threads/{thread}/history",
            get(thread_history),
        )
        .route(
            "/v1/sessions/{id}/threads/{thread}/accounts",
            get(thread_accounts),
        )
        .route(
            "/v1/sessions/{id}/threads/{thread}/info",
            get(thread_session_info),
        )
        .fallback(unknown_endpoint)
        .layer(axum::extract::DefaultBodyLimit::max(
            super::REQUEST_BODY_LIMIT,
        ))
        // Outside the routes rather than per handler, so an unauthorized
        // peer cannot even probe which endpoints exist.
        .layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            authorize,
        ))
        .with_state(state)
}

/// Reject a peer the gate does not accept, before the request is routed.
async fn authorize(
    State(state): State<Arc<ServerState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    request: Request,
    next: Next,
) -> Response {
    match state.gate.authorize(peer).await {
        Ok(_) => next.run(request).await,
        Err(err) => {
            tracing::warn!("refused {peer}: {err}");
            ApiError::from(err).into_response()
        }
    }
}

async fn hello(State(state): State<Arc<ServerState>>) -> Response {
    Json(state.host.hello()).into_response()
}

async fn open_target(
    State(state): State<Arc<ServerState>>,
    Path(session): Path<String>,
    Body(request): Body<aj_wire::OpenTargetRequest>,
) -> Result<Response, ApiError> {
    let thread = state.host.open_target(&session, request.thread).await?;
    Ok(Json(aj_wire::OpenTargetResponse { thread }).into_response())
}

async fn sessions(State(state): State<Arc<ServerState>>) -> Result<Response, ApiError> {
    Ok(Json(state.host.sessions().await?).into_response())
}

/// Create a session, answering 200 with its id.
///
/// A create that minted a session and could not apply everything asked of it
/// is a create: it answers 200 with the id and says what did not land, so
/// the client retags rather than creating a second session.
async fn create_session(
    State(state): State<Arc<ServerState>>,
    Body(request): Body<CreateSessionRequest>,
) -> Result<Response, ApiError> {
    let CreateSessionRequest {
        host,
        settings,
        prompt,
        tag,
        env,
    } = request;
    // Refuse a create meant for another host: a plain host accepts only an
    // absent `host` or its own id, it cannot create elsewhere. The rule is the
    // host's own, so this route and the in-process control surface refuse the
    // same request in the same words.
    state.host.creates_here(host.as_deref())?;
    let created = state
        .host
        .create_with(
            settings,
            prompt.map(|prompt| prompt.into_content()),
            tag,
            env,
        )
        .await;
    let created = match created {
        Ok(id) => SessionCreated {
            id,
            incomplete: None,
        },
        Err(CreateError::Refused(err)) => return Err(err.into()),
        // The session exists, so this is not a failed create: 200 with its
        // id, and the host's own words for what did not land on it.
        Err(CreateError::Incomplete(partial)) => SessionCreated {
            id: partial.session.clone(),
            incomplete: Some(partial.to_string()),
        },
    };
    Ok(Json(created).into_response())
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskOutputQuery {
    offset: u64,
}

#[derive(serde::Deserialize)]
struct TaskPath {
    task_id: String,
}

async fn task_output(
    State(state): State<Arc<ServerState>>,
    target: CommandTarget,
    Path(path): Path<TaskPath>,
    query: Result<Query<TaskOutputQuery>, axum::extract::rejection::QueryRejection>,
) -> Result<Response, ApiError> {
    let task = task_id(&path.task_id)?;
    let Query(query) = query.map_err(|_| ApiError::invalid("invalid task output offset query"))?;
    Ok(Json(
        state
            .host
            .task_output(&target.id, target.thread, task, query.offset)
            .await?,
    )
    .into_response())
}

async fn kill_task(
    State(state): State<Arc<ServerState>>,
    target: CommandTarget,
    Path(path): Path<TaskPath>,
    Body(_request): Body<EmptyRequest>,
) -> Result<Response, ApiError> {
    let task = task_id(&path.task_id)?;
    accepted(
        target
            .command(&state.host, Command::KillTask { task })
            .await?,
    )
}

async fn goal_command(
    State(state): State<Arc<ServerState>>,
    session: CommandTarget,
    Body(request): Body<aj_wire::GoalRequest>,
) -> Result<Response, ApiError> {
    match session.command(&state.host, Command::Goal(request)).await? {
        CommandOutcome::Goal(goal) => Ok(Json(aj_wire::GoalOutcome { goal }).into_response()),
        outcome => accepted(outcome),
    }
}

/// Withdraw one agent's pending message, or clear the session's queues.
///
/// A withdrawal answers 200 with the text it took, which is what makes a
/// client's dequeue-into-the-editor gesture work. A clear is an ordinary
/// mutation.
async fn queue_command(
    State(state): State<Arc<ServerState>>,
    session: CommandTarget,
    Body(request): Body<QueueRequest>,
) -> Result<Response, ApiError> {
    let op = match request.op {
        QueueOperation::Remove => QueueOp::Remove {
            agent: request.agent.unwrap_or(AgentId::Main),
        },
        QueueOperation::Clear => QueueOp::Clear,
    };
    let outcome = session.command(&state.host, Command::Queue(op)).await?;
    match outcome {
        CommandOutcome::Withdrawn(text) => Ok(Json(QueueOutcome { text }).into_response()),
        outcome => accepted(outcome),
    }
}

/// Previews for the sessions named by repeated `session` parameters, the
/// same key the events route reads.
async fn session_previews(
    State(state): State<Arc<ServerState>>,
    Query(params): Query<Vec<(String, String)>>,
) -> Result<Response, ApiError> {
    let sessions: Vec<String> = params
        .into_iter()
        .filter(|(key, _)| key == "session")
        .map(|(_, value)| value)
        .collect();
    let previews = state.host.session_previews_for(&sessions).await?;
    Ok(Json(aj_wire::SessionPreviews {
        previews: previews
            .iter()
            .map(aj_app::session_preview::to_wire)
            .collect(),
        incomplete: Vec::new(),
    })
    .into_response())
}

async fn all_prompt_history(State(state): State<Arc<ServerState>>) -> Response {
    history_stream(state, None)
}

async fn prompt_history(
    State(state): State<Arc<ServerState>>,
    Path(session): Path<String>,
) -> Response {
    history_stream(state, Some(session))
}

fn history_stream(state: Arc<ServerState>, session: Option<String>) -> Response {
    super::history::response(super::history::snapshots(move |updates| async move {
        state
            .host
            .prompt_history(session.as_deref(), updates)
            .await
            .map_err(|err| ErrorResponse {
                code: err.code().to_string(),
                message: err.to_string(),
            })
    }))
}

#[derive(serde::Deserialize)]
struct HistoryQuery {
    before: u64,
    limit: u64,
    /// A sub-agent's index. Absent for the main agent.
    agent: Option<usize>,
}

async fn history(
    State(state): State<Arc<ServerState>>,
    Path(session): Path<String>,
    query: Result<Query<HistoryQuery>, axum::extract::rejection::QueryRejection>,
) -> Result<Response, ApiError> {
    let Query(query) = query.map_err(|_| ApiError::invalid("invalid history query"))?;
    let page = state
        .host
        .history(
            &session,
            query.agent.map_or(AgentId::Main, AgentId::Sub),
            query.before,
            query.limit,
        )
        .await?;
    Ok(Json(page).into_response())
}

#[derive(serde::Deserialize)]
struct ThreadQuery {
    thread: Option<ThreadId>,
}

impl<S: Send + Sync> FromRequestParts<S> for ThreadQuery {
    type Rejection = ApiError;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &S,
    ) -> Result<Self, Self::Rejection> {
        let Query(query) = Query::<Self>::from_request_parts(parts, state)
            .await
            .map_err(|_| ApiError::invalid("invalid thread query"))?;
        Ok(query)
    }
}

async fn export_html(
    State(state): State<Arc<ServerState>>,
    Path(session): Path<String>,
    query: ThreadQuery,
) -> Result<Response, ApiError> {
    Ok(Json(state.host.export_html_at(&session, query.thread).await?).into_response())
}

async fn provider_usage(
    State(state): State<Arc<ServerState>>,
    Path(session): Path<String>,
) -> Result<Response, ApiError> {
    Ok(Json(state.host.provider_usage(&session).await?).into_response())
}

async fn reset_provider_usage(
    State(state): State<Arc<ServerState>>,
    Path(session): Path<String>,
    Body(request): Body<aj_wire::UsageResetRequest>,
) -> Result<Response, ApiError> {
    Ok(Json(state.host.reset_provider_usage(&session, &request).await?).into_response())
}

async fn session_info(
    State(state): State<Arc<ServerState>>,
    Path(session): Path<String>,
) -> Result<Response, ApiError> {
    let stats = state.host.session_info(&session).await?;
    Ok(Json(aj_app::session_info::to_wire(&stats)).into_response())
}

async fn environment(
    State(state): State<Arc<ServerState>>,
    Path(session): Path<String>,
) -> Result<Response, ApiError> {
    Ok(Json(state.host.environment(&session).await?).into_response())
}

async fn env_command(
    State(state): State<Arc<ServerState>>,
    session: CommandTarget,
    Body(request): Body<EnvRequest>,
) -> Result<Response, ApiError> {
    accepted(
        session
            .command(
                &state.host,
                Command::Env {
                    key: request.key,
                    value: request.value,
                },
            )
            .await?,
    )
}

#[derive(serde::Deserialize)]
struct AccountsQuery {
    provider: Option<String>,
}

async fn credential_overview(
    State(state): State<Arc<ServerState>>,
    Path(session): Path<String>,
) -> Result<Response, ApiError> {
    Ok(Json(state.host.credential_overview(&session).await?).into_response())
}

async fn credential_command(
    State(state): State<Arc<ServerState>>,
    Path(session): Path<String>,
    Body(request): Body<aj_wire::CredentialMutation>,
) -> Result<Response, ApiError> {
    Ok(Json(state.host.mutate_credentials(&session, request).await?).into_response())
}

async fn accounts(
    State(state): State<Arc<ServerState>>,
    Path(session): Path<String>,
    query: Result<Query<AccountsQuery>, axum::extract::rejection::QueryRejection>,
) -> Result<Response, ApiError> {
    let Query(query) = query.map_err(|_| ApiError::invalid("invalid accounts query"))?;
    Ok(Json(
        state
            .host
            .accounts(&session, query.provider.as_deref())
            .await?,
    )
    .into_response())
}

async fn account(
    State(state): State<Arc<ServerState>>,
    session: CommandTarget,
    Body(request): Body<AccountRequest>,
) -> Result<Response, ApiError> {
    accepted(
        session
            .command(
                &state.host,
                Command::Account {
                    provider: request.provider,
                    account: request.account,
                },
            )
            .await?,
    )
}

/// The matched route decides the scope. A malformed explicit thread target
/// must never fall back to a session command.
struct CommandTarget {
    id: String,
    thread: Option<ThreadId>,
}

impl<S: Send + Sync> FromRequestParts<S> for CommandTarget {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &S,
    ) -> Result<Self, Self::Rejection> {
        let invalid = || ApiError::invalid("invalid thread target").into_response();
        let explicit = parts
            .extensions
            .get::<MatchedPath>()
            .ok_or_else(invalid)?
            .as_str()
            .contains("/threads/");
        let Path(params) =
            Path::<std::collections::HashMap<String, String>>::from_request_parts(parts, state)
                .await
                .map_err(IntoResponse::into_response)?;
        let id = params.get("id").cloned().ok_or_else(invalid)?;
        let thread = if explicit {
            let thread = params
                .get("thread")
                .ok_or_else(invalid)?
                .parse::<ThreadId>()
                .map_err(|_| invalid())?;
            if thread.is_nil() {
                return Err(invalid());
            }
            Some(thread)
        } else {
            None
        };
        Ok(Self { id, thread })
    }
}

impl CommandTarget {
    fn checked_thread(&self, host: &SessionHost) -> Result<ThreadId, ApiError> {
        let thread = self
            .thread
            .ok_or_else(|| ApiError::invalid("missing thread"))?;
        Ok(host.checked_thread(&self.id, thread)?)
    }

    async fn command(
        &self,
        host: &SessionHost,
        command: Command,
    ) -> Result<CommandOutcome, HostError> {
        match self.thread {
            Some(thread) => {
                host.thread_command(host.checked_thread(&self.id, thread)?, command)
                    .await
            }
            None => host.command(&self.id, command).await,
        }
    }
}

async fn delete(
    State(state): State<Arc<ServerState>>,
    target: CommandTarget,
    Body(request): Body<aj_wire::DeleteRequest>,
) -> Result<Json<aj_wire::Deletion>, ApiError> {
    Ok(Json(
        state
            .host
            .delete(&target.id, target.thread, request.confirm.as_ref())
            .await?,
    ))
}

async fn fork_thread(
    State(state): State<Arc<ServerState>>,
    target: CommandTarget,
    Body(request): Body<aj_wire::ForkRequest>,
) -> Result<Response, ApiError> {
    Ok(Json(
        state
            .host
            .fork(target.checked_thread(&state.host)?, request)
            .await?,
    )
    .into_response())
}

async fn thread_environment(
    State(state): State<Arc<ServerState>>,
    target: CommandTarget,
) -> Result<Response, ApiError> {
    Ok(Json(
        state
            .host
            .thread_environment(target.checked_thread(&state.host)?)
            .await?,
    )
    .into_response())
}

async fn thread_accounts(
    State(state): State<Arc<ServerState>>,
    target: CommandTarget,
    query: Result<Query<AccountsQuery>, axum::extract::rejection::QueryRejection>,
) -> Result<Response, ApiError> {
    let Query(query) = query.map_err(|_| ApiError::invalid("invalid accounts query"))?;
    Ok(Json(
        state
            .host
            .thread_accounts(
                target.checked_thread(&state.host)?,
                query.provider.as_deref(),
            )
            .await?,
    )
    .into_response())
}

async fn thread_session_info(
    State(state): State<Arc<ServerState>>,
    target: CommandTarget,
) -> Result<Response, ApiError> {
    let stats = state
        .host
        .thread_session_info(target.checked_thread(&state.host)?)
        .await?;
    Ok(Json(aj_app::session_info::to_wire(&stats)).into_response())
}

async fn thread_history(
    State(state): State<Arc<ServerState>>,
    target: CommandTarget,
    query: Result<Query<HistoryQuery>, axum::extract::rejection::QueryRejection>,
) -> Result<Response, ApiError> {
    let Query(query) = query.map_err(|_| ApiError::invalid("invalid history query"))?;
    let thread = target.checked_thread(&state.host)?;
    Ok(Json(
        state
            .host
            .thread_history(
                thread,
                query.agent.map_or(AgentId::Main, AgentId::Sub),
                query.before,
                query.limit,
            )
            .await?,
    )
    .into_response())
}

async fn prompt(
    State(state): State<Arc<ServerState>>,
    session: CommandTarget,
    Body(request): Body<PromptRequest>,
) -> Result<Response, ApiError> {
    let PromptRequest { agent, input } = request;
    accepted(
        session
            .command(
                &state.host,
                Command::Prompt {
                    agent: agent.unwrap_or(AgentId::Main),
                    content: input.into_content(),
                },
            )
            .await?,
    )
}

async fn steer(
    State(state): State<Arc<ServerState>>,
    session: CommandTarget,
    Body(request): Body<SteerRequest>,
) -> Result<Response, ApiError> {
    let SteerRequest { text, agent } = request;
    accepted(
        session
            .command(
                &state.host,
                Command::Steer {
                    agent: agent.unwrap_or(AgentId::Main),
                    text,
                },
            )
            .await?,
    )
}

async fn cancel(
    State(state): State<Arc<ServerState>>,
    session: CommandTarget,
    Body(request): Body<CancelRequest>,
) -> Result<Response, ApiError> {
    accepted(
        session
            .command(
                &state.host,
                Command::Cancel {
                    agent: request.agent.unwrap_or(AgentId::Main),
                },
            )
            .await?,
    )
}

async fn kill_agent(
    State(state): State<Arc<ServerState>>,
    session: CommandTarget,
    Body(request): Body<KillAgentRequest>,
) -> Result<Response, ApiError> {
    accepted(
        session
            .command(
                &state.host,
                Command::KillAgent {
                    agent: request.agent,
                },
            )
            .await?,
    )
}

async fn continue_turn(
    State(state): State<Arc<ServerState>>,
    session: CommandTarget,
    Body(_request): Body<EmptyRequest>,
) -> Result<Response, ApiError> {
    accepted(session.command(&state.host, Command::Continue).await?)
}

async fn compact(
    State(state): State<Arc<ServerState>>,
    session: CommandTarget,
    Body(request): Body<CompactRequest>,
) -> Result<Response, ApiError> {
    accepted(
        session
            .command(
                &state.host,
                Command::Compact {
                    instructions: request.instructions,
                },
            )
            .await?,
    )
}

async fn models(
    State(state): State<Arc<ServerState>>,
    Path(session): Path<String>,
) -> Result<Response, ApiError> {
    Ok(Json(state.host.models(&session).await?).into_response())
}

async fn config(
    State(state): State<Arc<ServerState>>,
    Path(session): Path<String>,
    query: ThreadQuery,
) -> Result<Response, ApiError> {
    Ok(Json(state.host.config(&session, query.thread).await?).into_response())
}

async fn edit_config(
    State(state): State<Arc<ServerState>>,
    Path(session): Path<String>,
    query: ThreadQuery,
    Body(edit): Body<aj_wire::ConfigEdit>,
) -> Result<Response, ApiError> {
    state.host.edit_config(&session, query.thread, edit).await?;
    accepted(CommandOutcome::Accepted)
}

async fn skills(
    State(state): State<Arc<ServerState>>,
    Path(session): Path<String>,
    query: ThreadQuery,
) -> Result<Response, ApiError> {
    Ok(Json(state.host.skills(&session, query.thread).await?).into_response())
}

async fn toggle_skill(
    State(state): State<Arc<ServerState>>,
    Path(session): Path<String>,
    query: ThreadQuery,
    Body(toggle): Body<aj_wire::SkillToggle>,
) -> Result<Response, ApiError> {
    state
        .host
        .toggle_skill(&session, query.thread, toggle)
        .await?;
    accepted(CommandOutcome::Accepted)
}

async fn settings(
    State(state): State<Arc<ServerState>>,
    session: CommandTarget,
    Body(request): Body<SettingsRequest>,
) -> Result<Response, ApiError> {
    let change = settings_change(&state.host, request)?;
    accepted(
        session
            .command(&state.host, Command::Settings(change))
            .await?,
    )
}

/// Name a stored thread or an unsaved draft.
async fn tag(
    State(state): State<Arc<ServerState>>,
    session: CommandTarget,
    Body(request): Body<TagRequest>,
) -> Result<Response, ApiError> {
    let tag = normalized_tag(&request.tag)?;
    accepted(session.command(&state.host, Command::Tag { tag }).await?)
}

/// Set or clear the session's archived bit.
///
/// Accepted whatever the session is doing: the bit is display metadata, and a
/// refusal while a turn ran would be exactly the lifecycle coupling it is not
/// allowed to have.
async fn archive(
    State(state): State<Arc<ServerState>>,
    session: CommandTarget,
    Body(request): Body<ArchiveRequest>,
) -> Result<Response, ApiError> {
    accepted(
        session
            .command(
                &state.host,
                Command::Archive {
                    archived: request.archived,
                },
            )
            .await?,
    )
}

/// The label as the store keeps it, `None` for anything that clears it.
///
/// Resolved here rather than in the host for the same reason a head target
/// is: a label the store would refuse is a malformed request, and refusing it
/// at this layer costs the session neither a materialization nor its lock.
fn normalized_tag(tag: &str) -> Result<Option<String>, ApiError> {
    normalize_tag(tag).map_err(|err| ApiError::invalid(format!("tag: {err}")))
}

/// Open the unified event stream, attaching every named session.
///
/// The attach happens before the response is returned, so what comes back is
/// a stream whose blocks are already on their way. A session the host cannot
/// serve is refused on that stream with an `error` frame rather than failing
/// the request, so one dead or locked id never costs a client its healthy
/// sessions. A status is left for what is wrong with the request itself.
async fn events(
    State(state): State<Arc<ServerState>>,
    Query(params): Query<Vec<(String, String)>>,
) -> Result<Sse<impl Stream<Item = Result<Event, aj_agent::BoxError>>>, ApiError> {
    let requests = attach_requests(&params)?;
    let attachment = state
        .host
        .attach_with(&requests, list_frames(&params)?)
        .await?;
    Ok(Sse::new(frame_stream(attachment, state.heartbeat)))
}

async fn unknown_endpoint() -> ApiError {
    ApiError {
        status: StatusCode::NOT_FOUND,
        code: "unknown_endpoint",
        message: "no such endpoint on this host".to_string(),
    }
}

/// The task id in a path segment, as the protocol's error shape rather than
/// the framework's own rejection for a segment that is not one.
fn task_id(raw: &str) -> Result<TaskId, ApiError> {
    raw.parse()
        .map_err(|_| ApiError::invalid(format!("{raw:?} is not a task id")))
}

/// A session mutation's answer: 202, effects are observable on the stream.
fn accepted(outcome: CommandOutcome) -> Result<Response, ApiError> {
    match outcome {
        CommandOutcome::Accepted => Ok(StatusCode::ACCEPTED.into_response()),
        CommandOutcome::Incomplete(message) => Ok((
            StatusCode::ACCEPTED,
            Json(aj_wire::CommandAcceptance {
                incomplete: Some(message),
                confirmation: None,
            }),
        )
            .into_response()),
        CommandOutcome::Confirmed(confirmation) => Ok((
            StatusCode::ACCEPTED,
            Json(aj_wire::CommandAcceptance {
                incomplete: None,
                confirmation: Some(confirmation),
            }),
        )
            .into_response()),
        CommandOutcome::Withdrawn(_) | CommandOutcome::Goal(_) => Err(ApiError {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            code: "internal",
            message: "the host returned data for a command that takes none".to_string(),
        }),
    }
}

/// Parse the stream's repeatable `session=<id>[@<epoch>:<seq>]` parameters.
///
/// Unknown parameters are ignored: closed schemas are for JSON command bodies,
/// not for attach queries. Attaching nothing is legal:
/// that is the control connection a gateway opens for `list` frames alone.
///
/// The id itself is not judged here. It is opaque at this layer, and the
/// host's own gate refuses anything its store could not hold, per session on
/// the stream, so an empty or malformed id is answered rather than failing
/// the request.
fn attach_requests(params: &[(String, String)]) -> Result<Vec<AttachRequest>, ApiError> {
    crate::remote::client::parse_attachments(params).map_err(ApiError::invalid)
}

/// Whether the stream asked to go without `list` frames, with `list=none`.
///
/// A value other than `none` is refused rather than ignored: a client that
/// spelled the opt-out wrong would otherwise be sent every directory it meant
/// to decline, and nothing on the stream would tell it so.
fn list_frames(params: &[(String, String)]) -> Result<ListFrames, ApiError> {
    let mut list = ListFrames::Included;
    for (key, value) in params {
        if key != "list" {
            continue;
        }
        if value != "none" {
            return Err(ApiError::invalid(format!(
                "list={value:?}: the only value is \"none\""
            )));
        }
        list = ListFrames::Omitted;
    }
    Ok(list)
}

/// One SSE `data:` line per frame, with a heartbeat frame whenever the
/// writer has been idle for `idle` and no attach block is still being written.
///
/// Each poll starts a fresh timeout, so any frame written restarts the idle
/// clock. Dropping the response drops this stream and with it the
/// [`Attachment`], which deregisters the subscriber.
///
/// The heartbeat is withheld while a block is incomplete because it is a claim
/// that the stream is healthy, and a block that stopped arriving is not. The
/// stream then goes silent and the client's ordinary stream-loss recovery
/// re-attaches. A block's only waits are the session's log lock, which appends
/// hold briefly, and the client reading it, which is not silence on its side.
///
/// After a lossy frame the writer holds off for [`LOSSY_PACE`] while the queue
/// can coalesce. Frames published meanwhile stay in the outbound queue, where
/// a newer snapshot replaces the queued one of its key. Queued reliable frames
/// suppress further holds, so distinct snapshot keys cannot stack pacing
/// windows ahead of a completion. Reading stays FIFO, without a second buffer.
/// A reliable frame arriving during a hold waits at most that one window.
/// Attach blocks carry no lossy frames, so a block is never held.
fn frame_stream(
    attachment: Attachment,
    idle: Duration,
) -> impl Stream<Item = Result<Event, aj_agent::BoxError>> {
    let start = (attachment, None);
    futures::stream::unfold(Some(start), move |state| async move {
        let (mut attachment, held_until) = state?;
        if let Some(deadline) = held_until
            && attachment.can_coalesce()
        {
            tokio::time::sleep_until(deadline).await;
        }
        let frame = loop {
            match tokio::time::timeout(idle, attachment.recv()).await {
                Ok(Some(frame)) => break frame,
                Ok(None) => return None,
                Err(_) if attachment.serving_blocks() => continue,
                Err(_) => break Frame::Heartbeat,
            }
        };
        let held_until = frame
            .is_lossy()
            .then(|| tokio::time::Instant::now() + LOSSY_PACE);
        match serde_json::to_string(&frame) {
            Ok(json) => Some((
                Ok(Event::default().data(json)),
                Some((attachment, held_until)),
            )),
            // A frame this host built that will not serialize is a host bug.
            // Ending the stream makes the client reconnect and re-sync,
            // which is the only honest answer: skipping it would silently
            // drop a reliable frame.
            Err(err) => Some((Err(err.into()), None)),
        }
    })
}

/// Resolve a settings request into the single axis the host applies.
///
/// Exactly one axis per request: the host applies, logs and publishes one
/// change at a time, and a body naming two would leave a client guessing
/// which one a refusal referred to.
fn settings_change(
    host: &SessionHost,
    request: SettingsRequest,
) -> Result<SettingsChange, ApiError> {
    let SettingsRequest {
        agent,
        change,
        persist,
        ..
    } = request;
    let oracle = change.oracle();
    let is_oracle = oracle != SessionSettings::default();
    let named = [&change.model, &change.oracle_model]
        .into_iter()
        .filter(|v| v.is_some())
        .count()
        + [
            &change.thinking,
            &change.thinking_display,
            &change.speed,
            &change.verbosity,
            &change.oracle_thinking,
            &change.oracle_verbosity,
        ]
        .into_iter()
        .filter(|v| v.is_some())
        .count();
    if named != 1 {
        return Err(ApiError::invalid(format!(
            "a settings change names {named} axes: send exactly one model, thinking, thinking_display, speed, verbosity, oracle_model, oracle_thinking, or oracle_verbosity"
        )));
    }
    if is_oracle && agent.is_some_and(|agent| agent != AgentId::Main) {
        return Err(ApiError::invalid("Oracle settings belong to the session"));
    }
    let account = change.account.clone();
    let SessionSettings {
        model,
        thinking,
        thinking_display,
        speed,
        verbosity,
        ..
    } = if is_oracle { oracle } else { change };
    if account.is_some() {
        return Err(ApiError::invalid(
            "account changes use the account endpoint",
        ));
    }

    let mut axes = Vec::new();
    if let Some(selection) = model {
        // Resolved against the host's own catalog and credentials: the wire
        // carries the (api, url, name) triple, never a catalog object.
        axes.push(SettingsAxis::Model(
            host.resolve_model_selection(&selection)?,
        ));
    }
    if let Some(name) = thinking {
        axes.push(SettingsAxis::Thinking(
            thinking_config_from_name(&name).ok_or_else(|| {
                ApiError::invalid(format!(
                    "unknown thinking effort {name:?}. Expected off, minimal, low, medium, high, xhigh, or max"
                ))
            })?,
        ));
    }
    if let Some(name) = thinking_display {
        axes.push(SettingsAxis::ThinkingDisplay(
            thinking_display_from_name(&name).ok_or_else(|| {
                ApiError::invalid(format!(
                    "unknown thinking display {name:?}. Expected default, summarized, detailed, or omitted"
                ))
            })?,
        ));
    }
    if let Some(name) = speed {
        let canonical = if name.is_empty() || name.trim().eq_ignore_ascii_case("default") {
            "default".to_string()
        } else {
            name.parse::<aj_conf::ConfigSpeed>()
                .map_err(ApiError::invalid)?
                .to_string()
        };
        axes.push(SettingsAxis::Speed(
            speed_from_name(&canonical).ok_or_else(|| {
                ApiError::invalid(format!("invalid speed identifier {canonical:?}"))
            })?,
        ));
    }
    if let Some(name) = verbosity {
        // `"default"` is the vocabulary's unset value, as in the log's
        // settings entries and the local settings window.
        let verbosity = match name.as_str() {
            "default" => None,
            name => Some(name.parse::<ConfigVerbosity>().map_err(ApiError::invalid)?),
        };
        axes.push(SettingsAxis::Verbosity(verbosity));
    }

    let axis = axes.pop().expect("exactly one axis was named");
    let axis = if is_oracle {
        aj_app::settings::ModelTarget::Oracle.axis(axis)
    } else {
        axis
    };

    Ok(SettingsChange {
        agent: agent.unwrap_or(AgentId::Main),
        persist,
        axis,
    })
}

/// A JSON request body with the protocol's error shape for a malformed one.
///
/// An absent or blank body reads as `{}`. Unknown fields are refused
/// recursively by `aj-wire` before the handler can materialize or mutate a
/// session.
struct Body<T>(T);

impl<S, T> FromRequest<S> for Body<T>
where
    T: RequestBody,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        let bytes = Bytes::from_request(request, state)
            .await
            .map_err(|err| ApiError::invalid(err.body_text()))?;
        decode_request(&bytes)
            .map(Self)
            .map_err(|err| ApiError::invalid(err.to_string()))
    }
}

/// An unsuccessful response: the status plus the protocol's stable
/// `{code, message}` body.
struct ApiError {
    status: StatusCode,
    /// A stable snake_case token, so a client can branch on the reason
    /// without parsing prose.
    code: &'static str,
    message: String,
}

impl ApiError {
    fn invalid(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            code: "invalid_request",
            message: message.into(),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(ErrorResponse {
                code: self.code.to_string(),
                message: self.message,
            }),
        )
            .into_response()
    }
}

impl From<HostError> for ApiError {
    fn from(err: HostError) -> Self {
        let status = match &err {
            HostError::Invalid(_) => StatusCode::BAD_REQUEST,
            HostError::UnknownSession(_)
            | HostError::UnknownTask(_)
            | HostError::UnknownThread(_)
            | HostError::UnknownEntry(_) => StatusCode::NOT_FOUND,
            HostError::Conflict { .. } | HostError::Locked { .. } | HostError::Unsupported(_) => {
                StatusCode::CONFLICT
            }
            HostError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        if status == StatusCode::INTERNAL_SERVER_ERROR {
            tracing::warn!("the host failed internally: {err}");
        }
        Self {
            // The code is the host's own, so a refusal reads the same whether
            // it travels as this body or as an `error` frame.
            code: err.code(),
            status,
            message: err.to_string(),
        }
    }
}

impl From<IdentityError> for ApiError {
    fn from(err: IdentityError) -> Self {
        let (status, code) = match &err {
            IdentityError::Forbidden(_) | IdentityError::Lookup(_) => {
                (StatusCode::FORBIDDEN, "forbidden")
            }
            // A bind refusal happens before the listener exists, so it
            // cannot reach a request. Answering 500 keeps the mapping total
            // without inventing a status for it.
            IdentityError::UnsafeBind(_) => (StatusCode::INTERNAL_SERVER_ERROR, "internal"),
        };
        Self {
            status,
            code,
            // A rejected peer learns that it was rejected, not why: the
            // reason names the allowlist and the tailnet identity, which is
            // information for this host's log rather than for the caller.
            message: match status {
                StatusCode::FORBIDDEN => "this peer is not authorized".to_string(),
                _ => err.to_string(),
            },
        }
    }
}

#[cfg(test)]
mod stream_pacing_tests {
    use super::*;
    use aj_agent::events::AgentEvent;
    use aj_app::test_support::finalized_text_message;
    use aj_models::types::{TextContent, UserContent};
    use eventsource_stream::Eventsource;
    use futures::{FutureExt, StreamExt};

    use crate::remote::tests::{HostHandles, bounded, scripted, scripted_host};

    #[tokio::test]
    async fn queued_completions_do_not_wait_behind_snapshot_pacing() {
        let dir = tempfile::TempDir::new().unwrap();
        let host = scripted_host(
            &dir,
            scripted(
                vec![finalized_text_message("a generated reply"); 2],
                1,
                Duration::ZERO,
            ),
            HostHandles::new(&dir),
            None,
        );
        let mut requests = Vec::new();
        for _ in 0..2 {
            requests.push(AttachRequest {
                thread: None,
                session: host.create().await.unwrap(),
                cursor: None,
            });
        }
        let mut reference = host.attach(&requests).await.unwrap();
        let mut outgoing = host.attach(&requests).await.unwrap();
        for attachment in [&mut reference, &mut outgoing] {
            bounded("the attach tail", async {
                let mut caught_up = 0;
                loop {
                    match attachment.recv().await.unwrap() {
                        Frame::CaughtUp { .. } => caught_up += 1,
                        Frame::List { .. } => {
                            assert_eq!(caught_up, requests.len());
                            break;
                        }
                        _ => {}
                    }
                }
            })
            .await;
        }
        for request in &requests {
            assert!(matches!(
                host.command(
                    &request.session,
                    Command::Prompt {
                        agent: AgentId::Main,
                        content: vec![UserContent::Text(TextContent {
                            text: "reply".into(),
                            text_signature: None
                        })],
                    }
                )
                .await
                .unwrap(),
                CommandOutcome::Accepted
            ));
        }
        let expected = bounded("generated completions", async {
            let mut ends = 0;
            let mut reliable = Vec::new();
            while ends < requests.len() {
                let frame = reference.recv().await.unwrap();
                if let Frame::Event { event, .. } = &frame
                    && matches!(
                        event.known(),
                        Some(AgentEvent::AgentEnd {
                            agent_id: AgentId::Main,
                            ..
                        })
                    )
                {
                    ends += 1;
                }
                if !frame.is_lossy() {
                    reliable.push(serde_json::to_value(frame).unwrap());
                }
            }
            reliable
        })
        .await;

        // All producers have reached AgentEnd before freezing time. Only the
        // already-queued frames and the real HTTP body encoder are polled here.
        tokio::time::pause();
        let mut body = Box::pin(
            Sse::new(frame_stream(outgoing, HEARTBEAT))
                .into_response()
                .into_body()
                .into_data_stream()
                .eventsource(),
        );
        let mut actual = Vec::new();
        let mut snapshots = std::collections::BTreeSet::new();
        while actual.len() < expected.len() {
            let event = body
                .next()
                .now_or_never()
                .expect("queued reliable frames must not wait on a pacing timer")
                .expect("open HTTP body")
                .expect("encoded SSE");
            let frame: Frame = serde_json::from_str(&event.data).unwrap();
            if frame.is_lossy() {
                if let Frame::Event { session, event, .. } = &frame
                    && matches!(event.known(), Some(AgentEvent::MessageUpdate { .. }))
                {
                    snapshots.insert(session.clone());
                }
            } else {
                actual.push(serde_json::to_value(frame).unwrap());
            }
        }
        assert!(
            snapshots.len() == requests.len(),
            "distinct session snapshots precede completions"
        );
        assert_eq!(
            actual, expected,
            "all reliable frames retain their order and payloads"
        );
        drop(body);
        tokio::time::resume();
        host.shutdown().await;
    }
}

#[cfg(test)]
mod oracle_settings_tests {
    use super::*;

    #[tokio::test]
    async fn oracle_settings_share_axis_parsing_and_refuse_invalid_requests() {
        use crate::remote::tests::{HostHandles, scripted, scripted_host};
        let dir = tempfile::TempDir::new().unwrap();
        let host = scripted_host(
            &dir,
            scripted(Vec::new(), 0, std::time::Duration::ZERO),
            HostHandles::new(&dir),
            None,
        );
        for (level, expected) in [
            ("off", None),
            ("high", Some(aj_models::ThinkingConfig::High)),
        ] {
            let decoded = settings_change(
                &host,
                SettingsRequest {
                    persist: Default::default(),
                    agent: None,
                    change: SessionSettings {
                        oracle_thinking: Some(level.into()),
                        ..Default::default()
                    },
                },
            )
            .unwrap_or_else(|err| panic!("{}", err.message));
            assert!(
                matches!(decoded.axis, SettingsAxis::OracleThinking(value) if value == expected)
            );
        }
        for change in [
            SessionSettings {
                oracle_thinking: Some("high".into()),
                thinking: Some("off".into()),
                ..Default::default()
            },
            SessionSettings {
                oracle_thinking: Some("default".into()),
                ..Default::default()
            },
            SessionSettings {
                speed: Some("invalid mode".into()),
                ..Default::default()
            },
        ] {
            assert!(
                settings_change(
                    &host,
                    SettingsRequest {
                        persist: Default::default(),
                        agent: None,
                        change
                    }
                )
                .is_err()
            );
        }
        assert!(
            settings_change(
                &host,
                SettingsRequest {
                    persist: Default::default(),
                    agent: Some(AgentId::Sub(0)),
                    change: SessionSettings {
                        oracle_thinking: Some("off".into()),
                        ..Default::default()
                    }
                }
            )
            .is_err()
        );
    }
}
