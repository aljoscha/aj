//! A single Responses connection per agent, never per provider or cache key.
use std::{sync::Arc, time::Duration};

use openai_sdk::client::{Client, ClientError, ResponsesConnection};
use openai_sdk::types::responses::{CreateResponseRequest, ResponseInput, ResponseStreamEvent};
use sha2::{Digest, Sha256};
use tokio::sync::{Mutex, oneshot};
use tokio::time::{Instant, timeout};

use super::{
    codex,
    errors::classify_client_error,
    responses::{StreamState, append_assistant_message},
};
use crate::cancel::{SelectOutcome, select_cancel};
use crate::provider::{HttpClient, InferenceSession};
use crate::registry::ModelInfo;
use crate::streaming::{AssistantMessageEvent, AssistantMessageEventStream};
use crate::types::{Context, ResolvedApiKey, SimpleStreamOptions, StreamOptions, ThinkingLevel};

#[derive(Default, Clone)]
pub(super) struct Transport {
    pub http: HttpClient,
    slot: Option<Arc<Mutex<Slot>>>,
}

type Start =
    fn(ModelInfo, Context, StreamOptions, ThinkingLevel, Transport) -> AssistantMessageEventStream;

struct Session {
    transport: Transport,
    start: Start,
}

impl InferenceSession for Session {
    fn stream_simple(
        &mut self,
        model: &ModelInfo,
        context: &Context,
        options: &SimpleStreamOptions,
    ) -> AssistantMessageEventStream {
        (self.start)(
            model.clone(),
            context.clone(),
            options.base.clone(),
            options.reasoning.clone(),
            self.transport.clone(),
        )
    }
}

#[derive(Default)]
struct Slot {
    disabled: bool,
    idle: Option<IdleConnection>,
}

struct IdleConnection {
    checkout: oneshot::Sender<()>,
    task: tokio::task::JoinHandle<Option<Connection>>,
}

impl IdleConnection {
    fn park(mut connection: Connection) -> Self {
        let (checkout, requested) = oneshot::channel();
        let task = tokio::spawn(async move {
            tokio::select! {
                // Drain queued control frames before handing back the socket.
                biased;
                _ = connection.socket.wait_until_unusable() => None,
                _ = tokio::time::sleep_until(connection.opened + Duration::from_secs(55 * 60)) => None,
                result = requested => result.ok().map(|()| connection),
            }
        });
        Self { checkout, task }
    }

    async fn take(self) -> Option<Connection> {
        self.checkout.send(()).ok()?;
        self.task.await.ok()?
    }
}

struct Connection {
    socket: ResponsesConnection,
    identity: [u8; 32],
    opened: Instant,
    previous: Option<Baseline>,
}

// Keep a digest rather than a second transcript (including images) per idle thread.
// Hash the same replay projection used by the next full request, not AJ entry IDs.
struct Baseline {
    id: String,
    len: usize,
    digest: [u8; 32],
}

fn fingerprint(value: impl serde::Serialize) -> [u8; 32] {
    Sha256::digest(serde_json::to_vec(&value).expect("serializable Responses data")).into()
}

impl Baseline {
    fn suffix(&self, request: &mut CreateResponseRequest) -> Option<CreateResponseRequest> {
        let ResponseInput::Items(input) = &mut request.input else {
            return None;
        };
        if input.len() <= self.len {
            return None;
        }
        let suffix = input.split_off(self.len);
        let matches = fingerprint(&*request) == self.digest;
        let mut prefix = std::mem::replace(&mut request.input, ResponseInput::Items(suffix));
        let delta = matches.then(|| {
            let mut delta = request.clone();
            delta.previous_response_id = Some(self.id.clone());
            delta
        });
        if let (ResponseInput::Items(input), ResponseInput::Items(rest)) =
            (&mut prefix, &mut request.input)
        {
            input.append(rest);
        }
        request.input = prefix;
        delta
    }
}

pub(super) fn http_url(url: &str) -> String {
    match url.split_once("://") {
        Some(("ws", rest)) => format!("http://{rest}"),
        Some(("wss", rest)) => format!("https://{rest}"),
        _ => url.to_owned(),
    }
}

pub(super) fn notify_payload(options: &StreamOptions, request: &CreateResponseRequest) {
    if let Some(cb) = options.on_payload.as_ref() {
        match serde_json::to_value(request) {
            Ok(body) => cb.call(&body),
            Err(err) => tracing::warn!("on_payload serialization failed: {err}"),
        }
    }
}

impl Transport {
    pub fn session(&self, start: Start) -> Box<dyn InferenceSession> {
        Box::new(Session {
            transport: Self {
                http: Arc::clone(&self.http),
                slot: Some(Default::default()),
            },
            start,
        })
    }

    /// Return the untouched state for HTTP only if no generation was submitted.
    #[allow(clippy::too_many_arguments)]
    pub async fn try_websocket(
        &self,
        client: &Client,
        model: &ModelInfo,
        options: &StreamOptions,
        credential: &ResolvedApiKey,
        request: &mut CreateResponseRequest,
        mut state: StreamState,
        producer: &AssistantMessageEventStream,
        codex: bool,
    ) -> Option<StreamState> {
        let Some(slot) = &self.slot else {
            return Some(state);
        };
        let native = if codex {
            "https://chatgpt.com/backend-api"
        } else {
            "https://api.openai.com/v1"
        };
        if (client.base_url() != native
            && !model.base_url.starts_with("ws://")
            && !model.base_url.starts_with("wss://"))
            || std::env::var("AJ_OPENAI_TRANSPORT").as_deref() == Ok("http")
        {
            return Some(state);
        }
        let identity = fingerprint((
            &model.base_url,
            &model.id,
            &credential.key,
            &credential.account,
            &options.session_id,
            options.effective_prompt_cache_key(),
        ));
        let result = select_cancel(options.cancel.as_ref(), async {
            // Cancellation drops the checked-out socket, never returning unread
            // frames to a later inference. Only a clean terminal checks it in.
            let mut slot = slot.lock().await;
            if slot.disabled {
                return Ok(None);
            }
            let idle = match slot.idle.take() {
                Some(idle) => idle.take().await,
                None => None,
            };
            let mut connection = match idle.filter(|c| c.identity == identity) {
                Some(c) => c,
                None => {
                    let Ok(Ok(socket)) =
                        timeout(Duration::from_secs(10), client.connect_responses(codex)).await
                    else {
                        tracing::debug!("Responses upgrade failed, using HTTP for this agent");
                        slot.disabled = true;
                        return Ok(None);
                    };
                    Connection {
                        socket,
                        identity,
                        opened: Instant::now(),
                        previous: None,
                    }
                }
            };
            let delta = connection.previous.take().and_then(|b| b.suffix(request));
            let outgoing = delta.as_ref().unwrap_or(request);
            notify_payload(options, outgoing);
            connection.socket.create(outgoing).await?;
            let mut can_replay = delta.is_some();
            loop {
                let event = match connection.socket.next_event().await {
                    Err(ClientError::ApiError { error, .. })
                        if can_replay
                            && error.code.as_deref() == Some("previous_response_not_found") =>
                    {
                        can_replay = false;
                        notify_payload(options, request);
                        connection.socket.create(request).await?;
                        continue;
                    }
                    result => result?,
                };
                can_replay = false;
                let event = if codex {
                    codex::normalize_codex_event(event)
                } else {
                    event
                };
                let id = match &event {
                    ResponseStreamEvent::ResponseCompleted { response, .. }
                        if !response.id.is_empty() =>
                    {
                        Some(response.id.clone())
                    }
                    _ => None,
                };
                for out in state.process(event) {
                    producer.push(out)
                }
                if state.saw_terminal() {
                    return Ok(Some((slot, connection, id)));
                }
            }
        })
        .await;
        let terminal = match result {
            SelectOutcome::Cancelled => state.cancelled(),
            SelectOutcome::Ready(Err(err)) => state.client_failed(if codex {
                codex::classify_codex_client_error(&err)
            } else {
                classify_client_error(&err)
            }),
            SelectOutcome::Ready(Ok(None)) => return Some(state),
            SelectOutcome::Ready(Ok(Some((mut slot, mut connection, id)))) => {
                let terminal = state.finalize_or_truncate();
                if let AssistantMessageEvent::Done { message, .. } = &terminal {
                    if let (Some(id), ResponseInput::Items(input)) = (id, &mut request.input) {
                        let before = input.len();
                        append_assistant_message(message, input);
                        if input.len() > before {
                            connection.previous = Some(Baseline {
                                id,
                                len: input.len(),
                                digest: fingerprint(&*request),
                            });
                        }
                    }
                    slot.idle = Some(IdleConnection::park(connection));
                }
                terminal
            }
        };
        producer.push(terminal);
        None
    }
}
