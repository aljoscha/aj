//! OpenAI Codex Responses API provider.
//!
//! Implements the unified [`Provider`] trait against the Codex
//! deployment of the Responses API at
//! `https://chatgpt.com/backend-api/codex/responses`.
//!
//! Codex is a ChatGPT-Plus-gated mirror of [`super::responses`] with a
//! handful of wire-shape differences:
//!
//! - **Authentication.** The credential is the OAuth JWT
//!   not an API key. The provider decodes the JWT at request time and
//!   sends the `chatgpt-account-id` claim as a header.
//! - **System prompt routing.** Sent as the top-level `instructions`
//!   field rather than a `developer`/`system` input item.
//! - **Hardcoded request fields.** `store: false`, `tool_choice: "auto"`,
//!   and `parallel_tool_calls: true` are baked in; `strict`,
//!   `prompt_cache_retention`, `text.verbosity`, and `max_output_tokens`
//!   are never sent.
//! - **Event normalization.** Older `response.done` / `response.incomplete`
//!   event names are rewritten to `response.completed` before reaching
//!   the shared state machine. In-stream `error` / `response.failed`
//!   events are forwarded into that state machine and finalized as an
//!   `Error` that keeps the partial accumulated so far. The
//!   Codex-specific 429 friendly-message overlay applies to HTTP-level
//!   errors only.
//! - **Service-tier pricing.** Catalog mode rates take precedence. Without
//!   catalog modes, the legacy `gpt-5.5 + priority` estimate uses 2.5×
//!   (vs the default 2×).
//!
//! Everything else — the streaming state machine, reasoning
//! round-trip, composite tool-call IDs, usage parsing, stop-reason
//! mapping — is shared with [`super::responses`].

use futures::StreamExt;
use openai_sdk::client::{Client, ClientError};
use openai_sdk::types::common::ServiceTier as OpenAIServiceTier;
#[cfg(test)]
use openai_sdk::types::responses::ResponseStatus;
use openai_sdk::types::responses::{
    CreateResponseRequest, Reasoning, ReasoningSummaryMode, ResponseIncludable, ResponseInput,
    ResponseInputItem, ResponseInstructions, ResponseStreamEvent, ResponseTool, ResponseToolChoice,
};
use serde::Deserialize;
use serde_json::Value;

use super::websocket::Transport;
use crate::cancel::{SelectOutcome, select_cancel};
use crate::oauth::openai::extract_account_id;
use crate::provider::Provider;
use crate::registry::{ModelInfo, validate_thinking_level};
use crate::streaming::{AssistantMessageEvent, AssistantMessageEventStream};
use crate::transform::transform_messages;
#[cfg(any(test, feature = "test-support"))]
use crate::types::AssistantMessage;
#[cfg(test)]
use crate::types::StopReason;
use crate::types::{
    AssistantError, Context, ErrorCategory, ReasoningSummary as UnifiedReasoningSummary,
    SimpleStreamOptions, StreamOptions, ThinkingLevel, ToolDefinition,
};
// Used only by the `test-support` round-trip helpers below.
#[cfg(any(test, feature = "test-support"))]
use crate::types::ServiceTier;

use super::errors::{account_for_client_error, classify_client_error_with};
use super::responses::{
    CostMultiplierFn, StreamState, convert_messages, effective_service_tier, empty_partial,
    error_message, responses_reasoning_effort, verbosity_text_config,
};
#[cfg(any(test, feature = "test-support"))]
use super::responses::{append_assistant_message, parse_assistant_input_items_with_api};

/// `api` field reported on assistant messages produced by this provider.
pub(super) const API_NAME: &str = "openai-codex-responses";

/// Cost-multiplier function pointer for the Codex pricing curve. A
/// `const` lets the responses-shared `StreamState` pick up the
/// function pointer without an inline `as` cast at each call site.
pub(super) const CODEX_COST_MULTIPLIER: CostMultiplierFn = codex_cost_multiplier;

/// Default base URL for the Codex backend. The model registry sets the
/// same value (see `bundled_codex_seed`); this constant is the
/// fallback when the provider is invoked against a [`ModelInfo`] with
/// an empty `base_url`.
const DEFAULT_BASE_URL: &str = "https://chatgpt.com/backend-api";

/// Required `OpenAI-Beta` header value for the SSE Codex endpoint.
const OPENAI_BETA: &str = "responses=experimental";

/// Originator identifier sent on every Codex request. Matches the
/// value the OAuth flow uses for the authorize URL.
const ORIGINATOR: &str = "aj";

/// Provider with a reusable HTTP transport for the Codex Responses API.
#[derive(Default)]
pub struct OpenAiCodexResponsesProvider {
    transport: Transport,
}

impl Provider for OpenAiCodexResponsesProvider {
    fn inference_session(&self) -> Option<Box<dyn crate::provider::InferenceSession>> {
        Some(self.transport.session(spawn_stream))
    }

    fn supports_freeform_tools(&self) -> bool {
        true
    }

    fn stream(
        &self,
        model: &ModelInfo,
        context: &Context,
        options: &StreamOptions,
    ) -> AssistantMessageEventStream {
        spawn_stream(
            model.clone(),
            context.clone(),
            options.clone(),
            ThinkingLevel::Off,
            self.transport.clone(),
        )
    }

    fn stream_simple(
        &self,
        model: &ModelInfo,
        context: &Context,
        options: &SimpleStreamOptions,
    ) -> AssistantMessageEventStream {
        spawn_stream(
            model.clone(),
            context.clone(),
            options.base.clone(),
            options.reasoning.clone(),
            self.transport.clone(),
        )
    }
}

// ---------------------------------------------------------------------------
// Stream entry point
// ---------------------------------------------------------------------------

fn spawn_stream(
    model: ModelInfo,
    context: Context,
    options: StreamOptions,
    reasoning: ThinkingLevel,
    transport: Transport,
) -> AssistantMessageEventStream {
    let mut stream = AssistantMessageEventStream::new();
    let producer = stream.clone();
    let mut options = options;
    let token = options
        .cancel
        .as_ref()
        .map(|t| t.child_token())
        .unwrap_or_default();
    stream.cancel_on_drop(token.clone());
    options.cancel = Some(token);
    tokio::spawn(async move {
        run_stream(
            producer.clone(),
            model,
            context,
            options,
            reasoning,
            transport,
        )
        .await;
        producer.end();
    });
    stream
}

async fn run_stream(
    producer: AssistantMessageEventStream,
    model: ModelInfo,
    context: Context,
    options: StreamOptions,
    reasoning: ThinkingLevel,
    transport: Transport,
) {
    if let Err(err) = run_stream_inner(
        &producer, &model, &context, &options, &reasoning, &transport,
    )
    .await
    {
        producer.push(error_message(API_NAME, &model, None, err));
    }
}

async fn run_stream_inner(
    producer: &AssistantMessageEventStream,
    model: &ModelInfo,
    context: &Context,
    options: &StreamOptions,
    reasoning: &ThinkingLevel,
    transport: &Transport,
) -> Result<(), AssistantError> {
    if let Some(token) = options.cancel.as_ref()
        && token.is_cancelled()
    {
        producer.push(AssistantMessageEvent::aborted(empty_partial(
            API_NAME, model, None,
        )));
        return Ok(());
    }

    crate::provider::validate_tools(model, context)?;

    let credential =
        match select_cancel(options.cancel.as_ref(), options.resolve_api_key()).await {
            SelectOutcome::Ready(result) => result,
            SelectOutcome::Cancelled => {
                producer.push(AssistantMessageEvent::aborted(empty_partial(
                    API_NAME, model, None,
                )));
                return Ok(());
            }
        }
        .map_err(|err| {
            AssistantError::new(
                ErrorCategory::Auth,
                format!(
                    "openai-codex-responses provider: {err} \
                 (set api_key or api_key_resolver to the OAuth access token JWT)"
                ),
            )
        })?;

    // Reject a thinking level the model can't honour before building
    // the request: aj sends the chosen effort verbatim.
    if let Err(msg) = validate_thinking_level(model, reasoning) {
        return Err(AssistantError::new(ErrorCategory::InvalidRequest, msg));
    }

    // decode the JWT *at request time* so a refresh in flight
    // doesn't desync the header from the bearer token.
    // Not to be confused with `credential.account`: this is the
    // upstream ChatGPT account the token authenticates, read from the
    // JWT. `credential.account` is aj's own label for the credential
    // that produced the token.
    let account_id = extract_account_id(&credential.key).ok_or_else(|| {
        AssistantError::new(
            ErrorCategory::Auth,
            "openai-codex-responses: access token JWT missing chatgpt_account_id claim",
        )
    })?;

    let base_url = if model.base_url.is_empty() {
        DEFAULT_BASE_URL.to_string()
    } else {
        model.base_url.clone()
    };

    let mut client = Client::with_http_client(
        Some(super::websocket::http_url(&base_url)),
        credential.key.clone(),
        transport.http.get_or_init(reqwest::Client::new).clone(),
    )
    .with_extra_header("chatgpt-account-id", account_id)
    .with_extra_header("originator", ORIGINATOR)
    .with_extra_header("OpenAI-Beta", OPENAI_BETA)
    .with_extra_header("User-Agent", user_agent());

    // ChatGPT uses session_id for cache affinity. Correlation keeps the
    // actual agent identity, even when an inherited fork shares routing.
    if let Some(key) = options.effective_prompt_cache_key() {
        client = client.with_extra_header("session_id", key);
    }
    if let Some(sid) = options.session_id.as_deref() {
        client = client.with_extra_header("x-client-request-id", sid);
    }

    let mut request = build_request(model, context, options, reasoning);

    let state = StreamState::new_with_tier(
        API_NAME,
        model,
        request.service_tier.clone(),
        CODEX_COST_MULTIPLIER,
        credential.account.clone(),
    );
    let mut state = match transport
        .try_websocket(
            &client,
            model,
            options,
            &credential,
            &mut request,
            state,
            producer,
            true,
        )
        .await
    {
        Some(state) => state,
        None => return Ok(()),
    };
    super::websocket::notify_payload(options, &request);
    let mut sse = match select_cancel(
        options.cancel.as_ref(),
        client.codex_responses_stream(request),
    )
    .await
    {
        SelectOutcome::Ready(Ok(sse)) => sse,
        SelectOutcome::Ready(Err(err)) => {
            let account = account_for_client_error(&err, credential.account.as_deref());
            producer.push(error_message(
                API_NAME,
                model,
                account,
                classify_codex_client_error(&err),
            ));
            return Ok(());
        }
        SelectOutcome::Cancelled => {
            producer.push(state.cancelled());
            return Ok(());
        }
    };

    loop {
        match select_cancel(options.cancel.as_ref(), sse.next()).await {
            SelectOutcome::Ready(Some(Ok(ev))) => {
                for out in state.process(normalize_codex_event(ev)) {
                    producer.push(out);
                }
                // The shared state owns lifecycle terminal recognition for
                // Responses and Codex. Normalization only rewrites legacy
                // wire shapes into events that state already understands.
                if state.saw_terminal() {
                    break;
                }
            }
            SelectOutcome::Ready(Some(Err(err))) => {
                producer.push(state.client_failed(classify_codex_client_error(&err)));
                return Ok(());
            }
            SelectOutcome::Ready(None) => break,
            SelectOutcome::Cancelled => {
                producer.push(state.cancelled());
                return Ok(());
            }
        }
    }

    // A clean stream carries a terminal response lifecycle event before
    // closing. If the byte stream ends without one,
    // `finalize_or_truncate` emits a retryable transient `Error` rather
    // than a bogus `Done`.
    producer.push(state.finalize_or_truncate());
    Ok(())
}

/// Build the `User-Agent` header value, formatted as
/// `aj/<version> (<os> <arch>)`.
fn user_agent() -> String {
    format!(
        "aj/{} ({} {})",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
    )
}

// ---------------------------------------------------------------------------
// Error classification
// ---------------------------------------------------------------------------

/// Overlay the Codex-specific friendly 429 message on the
/// shared OpenAI client-error classifier.
pub(super) fn classify_codex_client_error(err: &ClientError) -> AssistantError {
    classify_client_error_with(err, |code, r#type, http_status, message| {
        friendly_codex_message(code, r#type, http_status, message)
            .unwrap_or_else(|| message.to_string())
    })
}

/// Build the "You have hit your ChatGPT usage limit" message
/// from optional `plan_type` / `resets_at` fields on the API error
/// payload. Returns `None` for non-usage-cap errors so the caller
/// falls back to the raw server message.
///
/// The official `ApiError` shape doesn't carry these Codex-specific
/// fields, so this helper re-parses the original error body when
/// available — the live SDK only surfaces the `code` / `message`, so
/// we accept the loss of `plan_type` / `resets_at` and emit the bare
/// friendly message in that case.
fn friendly_codex_message(
    code: Option<&str>,
    r#type: Option<&str>,
    http_status: u16,
    fallback_message: &str,
) -> Option<String> {
    let raw_code = code.or(r#type).map(str::to_lowercase).unwrap_or_default();
    let usage_shape = matches!(
        raw_code.as_str(),
        "usage_limit_reached" | "usage_not_included" | "rate_limit_exceeded",
    ) || http_status == 429;
    if !usage_shape {
        return None;
    }

    // Try to extract `plan_type` / `resets_at` from the fallback
    // message if it was a JSON body that fell through serde — the
    // openai-sdk's `ApiError` struct doesn't model these custom
    // fields, but they sometimes show up as JSON text in `message`.
    let (plan, mins) = parse_usage_metadata(fallback_message);
    Some(format_friendly_message(plan.as_deref(), mins))
}

#[derive(Deserialize)]
struct UsageErrorMetadata {
    #[serde(default)]
    plan_type: Option<String>,
    #[serde(default)]
    resets_at: Option<i64>,
}

fn parse_usage_metadata(body: &str) -> (Option<String>, Option<u64>) {
    let trimmed = body.trim();
    if !trimmed.starts_with('{') {
        return (None, None);
    }
    // The body may be either `{"plan_type":...,"resets_at":...}` or
    // `{"error":{...}}` — try the envelope shape first since it's
    // more specific. Fall back to the bare shape if the top-level
    // fields are populated directly.
    #[derive(Deserialize)]
    struct ErrorEnvelope {
        error: UsageErrorMetadata,
    }
    if let Ok(env) = serde_json::from_str::<ErrorEnvelope>(trimmed)
        && (env.error.plan_type.is_some() || env.error.resets_at.is_some())
    {
        return (env.error.plan_type, minutes_until(env.error.resets_at));
    }
    if let Ok(meta) = serde_json::from_str::<UsageErrorMetadata>(trimmed)
        && (meta.plan_type.is_some() || meta.resets_at.is_some())
    {
        return (meta.plan_type, minutes_until(meta.resets_at));
    }
    (None, None)
}

/// Minutes from now until a unix-seconds reset timestamp, reading the
/// wall clock for "now". Returns `None` for an absent timestamp or if
/// the system clock is before the unix epoch. The rounding lives in the
/// pure [`minutes_until_at`] so it stays testable without the clock.
fn minutes_until(resets_at: Option<i64>) -> Option<u64> {
    let now_secs = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_secs(),
    )
    .unwrap_or(i64::MAX);
    Some(minutes_until_at(resets_at?, now_secs))
}

/// Minutes between `now_secs` and `resets_at` (both unix seconds),
/// floored at 0 and rounded to the nearest minute.
#[allow(clippy::as_conversions)]
fn minutes_until_at(resets_at: i64, now_secs: i64) -> u64 {
    let delta_secs = resets_at.saturating_sub(now_secs).max(0);
    let minutes = (f64::from(i32::try_from(delta_secs).unwrap_or(i32::MAX)) / 60.0).round();
    minutes.max(0.0) as u64
}

fn format_friendly_message(plan_type: Option<&str>, mins: Option<u64>) -> String {
    let plan = match plan_type {
        Some(p) if !p.is_empty() => format!(" ({} plan)", p.to_lowercase()),
        _ => String::new(),
    };
    let when = match mins {
        Some(m) => format!(" Try again in ~{m} min."),
        None => String::new(),
    };
    if when.is_empty() {
        format!("You have hit your ChatGPT usage limit{plan}.")
    } else {
        format!("You have hit your ChatGPT usage limit{plan}.{when}")
    }
}

// ---------------------------------------------------------------------------
// Event normalization
// ---------------------------------------------------------------------------

/// Normalize the Codex event stream so it looks like a plain Responses
/// stream by the time it reaches the shared state machine.
///
/// - `response.done` / `response.incomplete` are rewritten to
///   `response.completed` with `response.status` normalized into the
///   recognized set.
/// - Everything else is forwarded unchanged.
///
/// Terminal recognition deliberately stays in the shared [`StreamState`].
/// This function translates wire dialect only.
pub(super) fn normalize_codex_event(ev: ResponseStreamEvent) -> ResponseStreamEvent {
    match ev {
        ResponseStreamEvent::Other(value) => {
            // Catch the legacy `response.done` shape (older event name
            // the Codex backend still emits in places): it deserializes
            // as `Other` because we don't have a variant for it. Detect
            // by `type` field and rewrite.
            if let Some(t) = value.get("type").and_then(Value::as_str)
                && (t == "response.done" || t == "response.incomplete")
            {
                return rewrite_legacy_done(value);
            }
            ResponseStreamEvent::Other(value)
        }
        other => other,
    }
}

/// Rewrite a `response.done` / `response.incomplete` event arriving as
/// an [`ResponseStreamEvent::Other`] into a typed
/// `response.completed`. We change the type label, normalize the inner
/// `response.status`, and rebuild the wire value so serde
/// deserialization re-fires through the strict variant. On any
/// failure we return the original value: feeding the state machine an
/// unknown event is safer than silently losing terminal information.
fn rewrite_legacy_done(value: Value) -> ResponseStreamEvent {
    let mut rewritten = value.clone();
    if let Some(obj) = rewritten.as_object_mut() {
        let old_type = obj
            .get("type")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_default();
        obj.insert(
            "type".to_string(),
            Value::String("response.completed".to_string()),
        );
        if old_type == "response.incomplete"
            && let Some(response) = obj.get_mut("response")
            && response.is_object()
        {
            // Preserve `Incomplete` status so the state machine picks
            // the right branch.
            let response_obj = response.as_object_mut().expect("response is object");
            response_obj
                .entry("status".to_string())
                .or_insert(Value::String("incomplete".to_string()));
        }
        normalize_response_status_in_value(obj);
    }
    match serde_json::from_value::<ResponseStreamEvent>(rewritten) {
        Ok(event) => event,
        Err(_) => ResponseStreamEvent::Other(value),
    }
}

/// Normalize the inner `response.status` in a raw JSON event, dropping
/// any value outside the recognized set so the strict deserializer
/// doesn't reject the rewritten event. Runs on the untyped legacy
/// `Other` path. The typed path needs no equivalent because
/// `ResponseStatus` can only deserialize recognized values.
fn normalize_response_status_in_value(obj: &mut serde_json::Map<String, Value>) {
    let Some(response) = obj.get_mut("response") else {
        return;
    };
    let Some(response_obj) = response.as_object_mut() else {
        return;
    };
    let Some(status) = response_obj.get("status").and_then(Value::as_str) else {
        return;
    };
    if !matches!(
        status,
        "completed" | "incomplete" | "failed" | "cancelled" | "queued" | "in_progress",
    ) {
        // Drop unrecognized statuses: the state machine's
        // `classify_status` treats `None` as the default Stop branch.
        response_obj.remove("status");
    }
}

// ---------------------------------------------------------------------------
// Cost multiplier
// ---------------------------------------------------------------------------

/// Legacy service-tier estimate when catalog mode rates are unavailable.
/// `gpt-5.5 + priority` uses 2.5× (vs the default 2×). `default`, `auto`,
/// `scale`, and no effective tier use 1×. A server-echoed tier wins.
pub(crate) fn codex_cost_multiplier(
    model_id: &str,
    server_tier: Option<&OpenAIServiceTier>,
    requested_tier: Option<&OpenAIServiceTier>,
) -> f64 {
    let effective = server_tier.or(requested_tier);
    match effective {
        Some(OpenAIServiceTier::Flex) => 0.5,
        Some(OpenAIServiceTier::Priority | OpenAIServiceTier::Fast) => {
            if model_id == "gpt-5.5" {
                2.5
            } else {
                2.0
            }
        }
        _ => 1.0,
    }
}

// ---------------------------------------------------------------------------
// Round-trip helpers
// ---------------------------------------------------------------------------

/// Serialize side of the round-trip invariant for `openai-codex-responses`:
/// project an [`AssistantMessage`] onto the typed input items the
/// Codex endpoint expects on the request side.
///
/// Identical wire shape to the public Responses API
/// ([`super::responses::assistant_message_to_input_items`]): both share the
/// same faithful input-item projection.
#[cfg(any(test, feature = "test-support"))]
pub fn assistant_message_to_input_items(message: &AssistantMessage) -> Vec<ResponseInputItem> {
    let mut out = Vec::new();
    append_assistant_message(message, &mut out);
    out
}

/// Inverse of [`assistant_message_to_input_items`]: parse a sequence
/// of Codex `input` items whose role is `assistant` (plus interleaved
/// reasoning / function_call items) back into a unified
/// [`AssistantMessage`] tagged with [`API_NAME`].
///
/// Symmetric to the streaming state machine, surfaced under the
/// `test-support` feature so the round-trip suite can replay request
/// bodies through the same parse path.
#[cfg(any(test, feature = "test-support"))]
pub fn parse_assistant_input_items(items: &[ResponseInputItem]) -> AssistantMessage {
    parse_assistant_input_items_with_api(API_NAME, items)
}

/// Replay a sequence of pre-decoded Codex stream events through the
/// provider's state machine and return the finalized
/// [`AssistantMessage`]. Each event runs through the
/// normalization layer first (legacy `response.done` /
/// `response.incomplete` rewrites, in-stream `error` /
/// `response.failed` forwarded as terminal events), then the
/// shared state machine consumes the normalized event under the
/// Codex API identifier and pricing curve.
///
/// Mirror of [`super::responses::replay_sse_events`] for round-trip
/// tests; the live provider uses the same machinery through
/// [`run_stream_inner`].
#[cfg(any(test, feature = "test-support"))]
pub fn replay_sse_events(
    model: &ModelInfo,
    events: impl IntoIterator<Item = ResponseStreamEvent>,
    requested_tier: Option<ServiceTier>,
) -> AssistantMessage {
    let mut state =
        StreamState::new_with(API_NAME, model, requested_tier, CODEX_COST_MULTIPLIER, None);
    for ev in events {
        let _ = state.process(normalize_codex_event(ev));
    }
    match state.finalize_or_truncate() {
        AssistantMessageEvent::Done { message, .. }
        | AssistantMessageEvent::Error { error: message, .. } => message,
        other => panic!("StreamState::finalize returned non-terminal event: {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Request body construction
// ---------------------------------------------------------------------------

fn build_request(
    model: &ModelInfo,
    context: &Context,
    options: &StreamOptions,
    reasoning: &ThinkingLevel,
) -> CreateResponseRequest {
    // system prompt routed via the top-level `instructions`
    // field, not as a developer/system input item. We seed `input`
    // empty — `convert_messages` only appends user/assistant/tool-
    // result items.
    let mut input: Vec<ResponseInputItem> = Vec::new();
    let transformed = transform_messages(&context.messages, model);
    convert_messages(&transformed, &mut input);

    let tools: Vec<ResponseTool> = context.tools.iter().map(to_codex_tool).collect();

    // reasoning configuration. Non-reasoning models reject the
    // `reasoning` parameter entirely. For reasoning models we send the
    // requested effort verbatim. `off` reaches here only for a model
    // whose vocabulary includes it (validated above), so it maps to an
    // explicit `reasoning_effort: "none"`.
    let (reasoning_cfg, include) = if model.reasoning {
        let summary = match options.reasoning_summary.as_ref() {
            Some(UnifiedReasoningSummary::Auto) | None => ReasoningSummaryMode::Auto,
            Some(UnifiedReasoningSummary::Detailed) => ReasoningSummaryMode::Detailed,
            Some(UnifiedReasoningSummary::Concise) => ReasoningSummaryMode::Concise,
        };
        (
            Some(Reasoning {
                effort: responses_reasoning_effort(model, reasoning),
                summary: Some(summary),
            }),
            vec![ResponseIncludable::ReasoningEncryptedContent],
        )
    } else {
        (None, Vec::new())
    };

    // The backend does not expose retention tuning. Cache affinity and
    // request correlation are separate, as in the headers above.
    let prompt_cache_key = options.effective_prompt_cache_key().map(str::to_owned);

    let service_tier = effective_service_tier(model, options, true);

    // instructions carries the system prompt (or the
    // default if the caller didn't set one).
    let instructions = context
        .system_prompt
        .clone()
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| "You are a helpful assistant.".to_string());

    CreateResponseRequest {
        model: model.id.clone(),
        input: ResponseInput::Items(input),
        instructions: Some(ResponseInstructions::String(instructions)),
        tools,
        // tool_choice always "auto".
        tool_choice: Some(ResponseToolChoice::String("auto".to_string())),
        // parallel_tool_calls always true.
        parallel_tool_calls: Some(true),
        // max_output_tokens omitted.
        max_output_tokens: None,
        temperature: options.temperature,
        reasoning: reasoning_cfg,
        text: verbosity_text_config(model, options),
        stream: Some(true),
        // store hardcoded false; server rejects true.
        store: Some(false),
        include,
        service_tier,
        prompt_cache_key,
        // prompt_cache_retention never sent.
        prompt_cache_retention: None,
        ..Default::default()
    }
}

/// Codex tools omit `strict` (the endpoint rejects requests
/// carrying it). Otherwise identical to the Responses tool shape.
fn to_codex_tool(tool: &ToolDefinition) -> ResponseTool {
    if tool.input_format.is_some() {
        return super::responses::to_response_tool(tool);
    }
    ResponseTool::Function {
        name: tool.name.clone(),
        description: Some(tool.description.clone()),
        parameters: Some(tool.parameters.clone()),
        strict: None,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::{InputModality, ModelCost};
    use crate::types::{
        ApiKeyResolver, AssistantContent, AssistantMessage as UnifiedAssistantMessage,
        CacheRetention, Message as UnifiedMessage, OnPayload, TextContent, ToolCall, UserContent,
        UserMessage,
    };
    use base64::Engine as _;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use openai_sdk::types::common::ApiError;
    use openai_sdk::types::common::ReasoningEffort;
    use openai_sdk::types::responses::MessagePhase;

    fn fake_model(id: &str, reasoning: bool) -> ModelInfo {
        ModelInfo {
            custom_auth: None,
            provider_name: None,
            supports_tools: true,
            output: vec![crate::registry::InputModality::Text],
            id: id.into(),
            name: id.into(),
            family: None,
            api: API_NAME.into(),
            provider: "openai-codex".into(),
            base_url: DEFAULT_BASE_URL.into(),
            reasoning,
            reasoning_options: Vec::new(),
            inherit_parent_context: false,
            supports_verbosity: false,
            default_verbosity: None,
            speed_modes: Vec::new(),
            default_speed: None,
            input: vec![InputModality::Text],
            cost: ModelCost {
                input: 1.0,
                output: 2.0,
                cache_read: 0.1,
                cache_write: 0.0,
                tiers: Vec::new(),
            },
            context_window: 200_000,
            max_tokens: 16_000,
        }
    }

    struct PricingCase {
        name: &'static str,
        model_id: &'static str,
        requested_tier: Option<ServiceTier>,
        server_tier: Option<OpenAIServiceTier>,
        expected_cost: (f64, f64, f64, f64, f64),
    }

    fn pricing_model(model_id: &str) -> ModelInfo {
        let mut model = fake_model(model_id, false);
        model.cost = ModelCost {
            input: 2.0,
            output: 4.0,
            cache_read: 1.0,
            cache_write: 8.0,
            tiers: Vec::new(),
        };
        model
    }

    fn pricing_completed_event(
        model_id: &str,
        server_tier: Option<OpenAIServiceTier>,
    ) -> ResponseStreamEvent {
        let mut event = serde_json::json!({
            "type": "response.completed",
            "sequence_number": 1,
            "response": {
                "id": "resp_pricing",
                "object": "response",
                "created_at": 0.0,
                "model": model_id,
                "output": [],
                "parallel_tool_calls": true,
                "tools": [],
                "status": "completed",
                "usage": {
                    "input_tokens": 2_000_000,
                    "output_tokens": 1_000_000,
                    "total_tokens": 3_000_000,
                    "input_tokens_details": {
                        "cached_tokens": 1_000_000
                    }
                }
            }
        });
        if let Some(server_tier) = server_tier {
            event["response"]["service_tier"] =
                serde_json::to_value(server_tier).expect("serialize service tier");
        }
        serde_json::from_value(event).expect("parse response.completed pricing event")
    }

    #[test]
    fn a_terminal_message_keeps_the_account_stamped_at_construction() {
        let state = StreamState::new_with(
            API_NAME,
            &fake_model("gpt-5.1", false),
            None,
            CODEX_COST_MULTIPLIER,
            Some("work".to_string()),
        );
        let terminal = state.finalize_or_truncate();
        assert_eq!(terminal.partial().account.as_deref(), Some("work"));
    }

    fn make_jwt(payload: &serde_json::Value) -> String {
        let header = URL_SAFE_NO_PAD.encode(b"{\"alg\":\"none\",\"typ\":\"JWT\"}");
        let body = URL_SAFE_NO_PAD.encode(payload.to_string().as_bytes());
        let sig = URL_SAFE_NO_PAD.encode(b"sig");
        format!("{header}.{body}.{sig}")
    }

    #[tokio::test]
    async fn live_speed_requests_and_accounting_share_the_effective_tier() {
        for (served, rates, expected, observed, fail) in [
            (Some("priority"), true, 38.0, Some("fast"), false),
            (Some("fast"), true, 38.0, Some("fast"), false),
            (None, true, 38.0, None, false),
            (Some("default"), true, 3.0, Some("standard"), false),
            (Some("future-tier"), true, 3.0, Some("future-tier"), false),
            (Some("priority"), false, 3.0, Some("fast"), false),
            (Some("ultrafast"), true, 3.0, Some("ultrafast"), false),
            (Some("flex"), true, 3.0, Some("flex"), false),
            (Some("scale"), true, 3.0, Some("scale"), false),
            (Some("auto"), true, 3.0, None, false),
            (Some(""), true, 3.0, None, false),
            (Some("priority"), true, 38.0, Some("fast"), true),
            (Some("default"), true, 3.0, Some("standard"), true),
            (None, true, 38.0, None, true),
        ] {
            let mut event = serde_json::json!({
                "type": "response.completed", "sequence_number": 1,
                "response": { "id":"resp_speed", "object":"response", "created_at":0.0,
                    "model":"gpt-5.5", "output":[], "parallel_tool_calls":true, "tools":[], "status":"completed",
                    "usage": {"input_tokens":1_000_000, "output_tokens":1_000_000, "total_tokens":2_000_000}
                }
            });
            if let Some(tier) = served {
                event["response"]["service_tier"] = tier.into();
            }
            if fail {
                event["type"] = "response.failed".into();
                event["response"]["status"] = "failed".into();
                event["response"]["error"] =
                    serde_json::json!({"code":"server_error", "message":"busy"});
            }
            let mut created = event.clone();
            created["type"] = "response.created".into();
            created["sequence_number"] = 0.into();
            created["response"]["status"] = "in_progress".into();
            created["response"]["service_tier"] = "priority".into();
            created["response"].as_object_mut().unwrap().remove("usage");
            let events = vec![created.to_string(), event.to_string()];
            let server =
                crate::provider_test_support::held_sse_server("POST /codex/responses", events)
                    .await;
            let mut model = fake_model("gpt-5.5", false);
            model.base_url = server.base_url.clone();
            model.speed_modes.push(crate::registry::SpeedMode {
                speed: crate::types::Speed::Fast,
                name: "Fast".into(),
                description: "".into(),
                wire_value: "priority".into(),
                cost: rates.then_some(crate::registry::ModelCost {
                    input: 7.0,
                    output: 31.0,
                    cache_read: 1.0,
                    cache_write: 0.0,
                    tiers: vec![],
                }),
            });
            let mut options = labeled_options(tokio_util::sync::CancellationToken::new());
            options.service_tier = None;
            options.speed = Some(crate::types::Speed::Fast);
            let payload = std::sync::Arc::new(std::sync::Mutex::new(None));
            let captured = std::sync::Arc::clone(&payload);
            options.on_payload = Some(OnPayload::new(move |value| {
                *captured.lock().unwrap() = Some(value.clone())
            }));
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                OpenAiCodexResponsesProvider::default()
                    .stream(&model, &Context::new("sys"), &options)
                    .result(),
            )
            .await
            .unwrap();
            server.finish().await;
            assert_eq!(
                payload.lock().unwrap().as_ref().unwrap()["service_tier"],
                "priority"
            );
            assert_eq!(
                result.stop_reason,
                if fail {
                    StopReason::Error
                } else {
                    StopReason::Stop
                }
            );
            assert_eq!(result.usage.total_tokens, 2_000_000);
            assert_eq!(result.usage.served_speed.as_deref(), observed);
            assert_eq!(
                result.usage.cost.total, expected,
                "reported tier {served:?}, published prices {rates}"
            );
        }
    }

    #[test]
    fn request_speed_modes_use_catalog_wire_values_and_safe_standard_fallback() {
        let mut model = fake_model("gpt-5.5", false);
        for (speed, wire) in [
            (crate::types::Speed::Fast, "priority"),
            (crate::types::Speed::Ultrafast, "ultrafast"),
            (crate::types::Speed::Flex, "flex"),
            (crate::types::Speed::Named("custom".into()), "custom-wire"),
        ] {
            model.speed_modes.push(crate::registry::SpeedMode {
                speed: speed.clone(),
                name: wire.into(),
                description: "".into(),
                wire_value: wire.into(),
                cost: None,
            });
            let options = StreamOptions {
                speed: Some(speed),
                ..Default::default()
            };
            let request =
                build_request(&model, &Context::new("sys"), &options, &ThinkingLevel::Off);
            assert_eq!(
                request.service_tier,
                Some(OpenAIServiceTier::from(wire.to_owned()))
            );
        }
        model.default_speed = Some(crate::types::Speed::Fast);
        let request = build_request(
            &model,
            &Context::new("sys"),
            &StreamOptions::default(),
            &ThinkingLevel::Off,
        );
        assert_eq!(request.service_tier, Some(OpenAIServiceTier::Priority));
        for speed in [
            crate::types::Speed::Standard,
            crate::types::Speed::Named("unsupported".into()),
        ] {
            let options = StreamOptions {
                speed: Some(speed),
                ..Default::default()
            };
            assert_eq!(
                build_request(&model, &Context::new("sys"), &options, &ThinkingLevel::Off)
                    .service_tier,
                None
            );
        }
        let options = StreamOptions {
            speed: Some(crate::types::Speed::Fast),
            service_tier: Some(crate::types::ServiceTier::Flex),
            ..Default::default()
        };
        assert_eq!(
            build_request(&model, &Context::new("sys"), &options, &ThinkingLevel::Off).service_tier,
            Some(OpenAIServiceTier::Flex)
        );
        model.speed_modes.clear();
        model.default_speed = None;
        let options = StreamOptions {
            speed: Some(crate::types::Speed::Fast),
            ..Default::default()
        };
        assert_eq!(
            build_request(&model, &Context::new("sys"), &options, &ThinkingLevel::Off).service_tier,
            None
        );
    }

    #[tokio::test]
    async fn json_string_function_call_streams_and_resumes_as_function() {
        crate::provider_test_support::raw_source::verify_json_string(
            fake_model("gpt-5.1", false),
            labeled_options(tokio_util::sync::CancellationToken::new()),
        )
        .await;
    }

    #[tokio::test]
    async fn raw_source_tools_stream_resume_and_cancel() {
        crate::provider_test_support::raw_source::verify(
            fake_model("gpt-5.1", false),
            labeled_options(tokio_util::sync::CancellationToken::new()),
        )
        .await;
    }

    fn labeled_options(cancel: tokio_util::sync::CancellationToken) -> StreamOptions {
        let mut options = StreamOptions {
            cancel: Some(cancel),
            ..StreamOptions::default()
        };
        options.set_api_key_resolver(Some(ApiKeyResolver::new(|| async {
            Ok(crate::types::ResolvedApiKey {
                key: make_jwt(&serde_json::json!({
                    "https://api.openai.com/auth": {
                        "chatgpt_account_id": "acct_1"
                    }
                })),
                account: Some("work".to_string()),
            })
        })));
        options
    }

    fn partial_text_events(text: &str) -> Vec<String> {
        [
            serde_json::json!({
                "type": "response.created",
                "sequence_number": 0,
                "response": {
                    "id": "resp_1", "object": "response", "created_at": 0.0,
                    "model": "gpt-5.5", "output": [], "parallel_tool_calls": true,
                    "tools": [], "status": "in_progress"
                }
            }),
            serde_json::json!({
                "type": "response.output_item.added",
                "sequence_number": 1,
                "output_index": 0,
                "item": {
                    "type": "message", "id": "msg_1", "content": [],
                    "role": "assistant", "status": "in_progress"
                }
            }),
            serde_json::json!({
                "type": "response.output_text.delta",
                "sequence_number": 2,
                "item_id": "msg_1", "output_index": 0, "content_index": 0,
                "delta": text
            }),
        ]
        .into_iter()
        .map(|event| event.to_string())
        .collect()
    }

    fn message_text(message: &AssistantMessage) -> String {
        message
            .content
            .iter()
            .filter_map(|content| match content {
                AssistantContent::Text(text) => Some(text.text.as_str()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn the_live_mid_stream_cancel_emits_an_aborted_terminal() {
        let created = serde_json::json!({
            "type": "response.created",
            "sequence_number": 0,
            "response": {
                "id": "resp_1",
                "object": "response",
                "created_at": 0.0,
                "model": "gpt-5.1",
                "output": [],
                "parallel_tool_calls": true,
                "tools": [],
                "status": "in_progress",
                "service_tier": "priority"
            }
        })
        .to_string();
        let server =
            crate::provider_test_support::held_sse_server("POST /codex/responses", vec![created])
                .await;
        let mut model = fake_model("gpt-5.1", false);
        model.base_url = server.base_url.clone();
        let token = tokio_util::sync::CancellationToken::new();
        let options = labeled_options(token.clone());
        let mut stream = OpenAiCodexResponsesProvider::default().stream(
            &model,
            &Context::new("system"),
            &options,
        );

        let start = tokio::time::timeout(std::time::Duration::from_secs(5), stream.next())
            .await
            .expect("provider emits Start")
            .expect("stream event");
        assert!(matches!(start, AssistantMessageEvent::Start { .. }));
        token.cancel();
        let terminal = tokio::time::timeout(std::time::Duration::from_secs(5), stream.result())
            .await
            .expect("cancel emits terminal");
        server.finish().await;

        assert_eq!(terminal.stop_reason, StopReason::Aborted);
        assert_eq!(terminal.usage.served_speed.as_deref(), Some("fast"));
        assert_eq!(terminal.account.as_deref(), Some("work"));
        assert_eq!(terminal.usage.total_tokens, 0);
        assert_eq!(terminal.usage.cost.total, 0.0);
    }

    #[tokio::test]
    async fn a_handshake_cancel_keeps_the_account_that_resolved() {
        let mut server =
            crate::provider_test_support::held_handshake_server("POST /codex/responses").await;
        let mut model = fake_model("gpt-5.1", false);
        model.base_url = server.base_url.clone();
        let token = tokio_util::sync::CancellationToken::new();
        let options = labeled_options(token.clone());
        let stream = OpenAiCodexResponsesProvider::default().stream(
            &model,
            &Context::new("system"),
            &options,
        );

        server.wait_for_request().await;
        token.cancel();
        let terminal = tokio::time::timeout(std::time::Duration::from_secs(5), stream.result())
            .await
            .expect("cancel emits terminal");
        server.finish().await;

        assert_eq!(terminal.stop_reason, StopReason::Aborted);
        assert_eq!(terminal.account.as_deref(), Some("work"));
    }

    #[tokio::test]
    async fn cancellation_before_the_codex_request_issues_nothing() {
        let server =
            crate::provider_test_support::openai_error_server("POST /codex/responses").await;
        let mut model = fake_model("gpt-5.1", false);
        model.base_url = server.base_url.clone();
        let token = tokio_util::sync::CancellationToken::new();
        let mut options = labeled_options(token.clone());
        options.on_payload = Some(OnPayload::new(move |_| token.cancel()));
        let stream = OpenAiCodexResponsesProvider::default().stream(
            &model,
            &Context::new("system"),
            &options,
        );

        let terminal = tokio::time::timeout(std::time::Duration::from_secs(5), stream.result())
            .await
            .expect("pre-request cancellation emits terminal");
        let requests = server.finish().await;

        assert_eq!(terminal.stop_reason, StopReason::Aborted);
        assert_eq!(terminal.account.as_deref(), Some("work"));
        assert_eq!(requests, 0, "cancellation precedes request issuance");
    }

    #[tokio::test]
    async fn an_http_error_keeps_the_account_whose_key_was_sent() {
        let server =
            crate::provider_test_support::openai_error_server("POST /codex/responses").await;
        let mut model = fake_model("gpt-5.1", false);
        model.base_url = server.base_url.clone();
        let options = labeled_options(tokio_util::sync::CancellationToken::new());
        let stream = OpenAiCodexResponsesProvider::default().stream(
            &model,
            &Context::new("system"),
            &options,
        );

        let terminal = tokio::time::timeout(std::time::Duration::from_secs(5), stream.result())
            .await
            .expect("HTTP error emits terminal");
        let requests = server.finish().await;

        assert_eq!(terminal.stop_reason, StopReason::Error);
        assert_eq!(
            terminal.error.as_ref().map(|error| error.category),
            Some(ErrorCategory::Auth)
        );
        assert_eq!(terminal.account.as_deref(), Some("work"));
        assert_eq!(terminal.usage.total_tokens, 0);
        assert_eq!(requests, 1, "one inference issues one HTTP request");
    }

    #[tokio::test]
    async fn a_live_sdk_read_failure_keeps_codex_state() {
        let mut events = partial_text_events("partial");
        let mut created: serde_json::Value = serde_json::from_str(&events[0]).unwrap();
        created["response"]["service_tier"] = "priority".into();
        events[0] = created.to_string();
        let server =
            crate::provider_test_support::failing_sse_server("POST /codex/responses", events).await;
        let mut model = fake_model("gpt-5.5", false);
        model.base_url = server.base_url.clone();
        let options = labeled_options(tokio_util::sync::CancellationToken::new());
        let mut stream = OpenAiCodexResponsesProvider::default().stream(
            &model,
            &Context::new("system"),
            &options,
        );

        let observed = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                match stream.next().await {
                    Some(AssistantMessageEvent::TextDelta { delta, .. }) => break delta,
                    Some(event) if event.is_terminal() => {
                        panic!("provider terminated before the opening text: {event:?}")
                    }
                    Some(_) => {}
                    None => panic!("provider stream ended before the opening text"),
                }
            }
        })
        .await
        .expect("provider emits opening text");
        assert_eq!(observed, "partial");
        server.finish().await;
        let terminal = tokio::time::timeout(std::time::Duration::from_secs(5), stream.result())
            .await
            .expect("body failure emits terminal");

        assert_eq!(terminal.stop_reason, StopReason::Error);
        assert_eq!(terminal.usage.served_speed.as_deref(), Some("fast"));
        assert_eq!(terminal.api, API_NAME);
        assert_eq!(terminal.model, "gpt-5.5");
        assert_eq!(terminal.response_id.as_deref(), Some("resp_1"));
        assert_eq!(terminal.account.as_deref(), Some("work"));
        assert_eq!(message_text(&terminal), "partial");
        assert_eq!(terminal.usage.total_tokens, 0);
        assert_eq!(terminal.usage.cost.total, 0.0);
        let error = terminal.error.expect("transport error retained");
        assert_eq!(error.category, ErrorCategory::Transient);
        assert!(
            error.message.contains("internal:"),
            "got: {}",
            error.message
        );
    }

    #[tokio::test]
    async fn a_legacy_codex_terminal_returns_before_the_http_body_closes() {
        let mut events = partial_text_events("complete");
        events.push(
            serde_json::json!({
                "type": "response.done",
                "sequence_number": 3,
                "response": {
                    "id": "resp_1", "object": "response", "created_at": 0.0,
                    "model": "gpt-5.5", "output": [], "parallel_tool_calls": true,
                    "tools": [], "status": "unknown_terminal_status",
                    "service_tier": "priority",
                    "usage": {
                        "input_tokens": 1_000_000,
                        "output_tokens": 1_000_000,
                        "total_tokens": 2_000_000
                    }
                }
            })
            .to_string(),
        );
        let server =
            crate::provider_test_support::held_sse_server("POST /codex/responses", events).await;
        let mut model = fake_model("gpt-5.5", false);
        model.base_url = server.base_url.clone();
        let options = labeled_options(tokio_util::sync::CancellationToken::new());
        let stream = OpenAiCodexResponsesProvider::default().stream(
            &model,
            &Context::new("system"),
            &options,
        );

        let terminal = tokio::time::timeout(std::time::Duration::from_secs(5), stream.result())
            .await
            .expect("legacy terminal returns before held HTTP body closes");
        server.finish().await;

        assert_eq!(terminal.stop_reason, StopReason::Stop);
        assert!(terminal.error.is_none());
        assert_eq!(terminal.api, API_NAME);
        assert_eq!(terminal.response_id.as_deref(), Some("resp_1"));
        assert_eq!(terminal.account.as_deref(), Some("work"));
        assert_eq!(message_text(&terminal), "complete");
        assert_eq!(terminal.usage.total_tokens, 2_000_000);
        assert!((terminal.usage.cost.total - 7.5).abs() < 1e-9);
    }

    #[test]
    fn user_agent_starts_with_aj_prefix() {
        let ua = user_agent();
        assert!(
            ua.starts_with("aj/"),
            "expected User-Agent to start with `aj/`, got `{ua}`"
        );
    }

    #[test]
    fn build_request_routes_system_prompt_to_instructions() {
        let mut ctx = Context::new("you are a test");
        ctx.messages.push(UnifiedMessage::User(UserMessage {
            content: vec![UserContent::text("hi")],
            timestamp: 0,
        }));
        let req = build_request(
            &fake_model("gpt-5.1", false),
            &ctx,
            &StreamOptions::default(),
            &ThinkingLevel::Off,
        );

        match &req.instructions {
            Some(ResponseInstructions::String(s)) => assert_eq!(s, "you are a test"),
            other => panic!("expected instructions=String, got {other:?}"),
        }
        // The system prompt must NOT be inlined as an input item.
        match &req.input {
            ResponseInput::Items(items) => {
                for item in items {
                    if let ResponseInputItem::Message { role, .. } = item {
                        assert!(
                            !matches!(
                                role,
                                openai_sdk::types::responses::InputRole::System
                                    | openai_sdk::types::responses::InputRole::Developer
                            ),
                            "system prompt leaked into input items: {item:?}"
                        );
                    }
                }
            }
            other => panic!("expected input=Items, got {other:?}"),
        }
    }

    #[test]
    fn build_request_uses_default_instructions_when_system_prompt_empty() {
        let ctx = Context::new("");
        let req = build_request(
            &fake_model("gpt-5.1", false),
            &ctx,
            &StreamOptions::default(),
            &ThinkingLevel::Off,
        );
        match &req.instructions {
            Some(ResponseInstructions::String(s)) => assert_eq!(s, "You are a helpful assistant."),
            other => panic!("expected instructions default, got {other:?}"),
        }
    }

    #[test]
    fn build_request_hardcodes_store_false_and_tool_choice_auto() {
        let ctx = Context::new("hello");
        let req = build_request(
            &fake_model("gpt-5.1", false),
            &ctx,
            &StreamOptions::default(),
            &ThinkingLevel::Off,
        );
        assert_eq!(req.store, Some(false));
        assert!(matches!(
            req.tool_choice,
            Some(ResponseToolChoice::String(ref s)) if s == "auto"
        ));
        assert_eq!(req.parallel_tool_calls, Some(true));
    }

    #[test]
    fn build_request_emits_verbosity_when_model_supports_it() {
        let mut model = fake_model("gpt-5.5", true);
        model.supports_verbosity = true;
        let ctx = Context::new("hello");
        let req = build_request(
            &model,
            &ctx,
            &StreamOptions {
                verbosity: Some(crate::types::Verbosity::High),
                ..Default::default()
            },
            &ThinkingLevel::Off,
        );
        let text = req
            .text
            .expect("text present when verbosity set + supported");
        assert_eq!(
            text.verbosity,
            Some(openai_sdk::types::common::Verbosity::High)
        );
    }

    #[test]
    fn build_request_omits_verbosity_when_model_unsupported() {
        // fake_model defaults supports_verbosity = false.
        let req = build_request(
            &fake_model("legacy", true),
            &Context::new("hello"),
            &StreamOptions {
                verbosity: Some(crate::types::Verbosity::High),
                ..Default::default()
            },
            &ThinkingLevel::Off,
        );
        assert!(
            req.text.is_none(),
            "unsupported model must omit text even when verbosity requested"
        );
    }

    #[test]
    fn build_request_omits_strict_text_verbosity_max_output_tokens_and_retention() {
        let ctx = Context::new("hello");
        let req = build_request(
            &fake_model("gpt-5.1", false),
            &ctx,
            &StreamOptions {
                max_tokens: Some(1000),
                cache_retention: CacheRetention::Long,
                session_id: Some("sid".into()),
                ..Default::default()
            },
            &ThinkingLevel::Off,
        );
        // text omitted: no verbosity requested in these options.
        assert!(req.text.is_none(), "text config must be omitted");
        // max_output_tokens omitted regardless of caller-provided cap.
        assert!(req.max_output_tokens.is_none());
        // prompt_cache_retention omitted regardless of cache_retention.
        assert!(req.prompt_cache_retention.is_none());
        // prompt_cache_key driven entirely by session_id.
        assert_eq!(req.prompt_cache_key.as_deref(), Some("sid"));
    }

    #[test]
    fn build_request_tool_omits_strict_field() {
        let mut ctx = Context::new("hello");
        ctx.tools.push(ToolDefinition {
            input_format: None,
            name: "ls".into(),
            description: "list directory".into(),
            parameters: serde_json::json!({"type":"object"}),
        });
        let req = build_request(
            &fake_model("gpt-5.1", false),
            &ctx,
            &StreamOptions::default(),
            &ThinkingLevel::Off,
        );
        let serialized = serde_json::to_value(&req).expect("serialize");
        let tools = serialized
            .get("tools")
            .and_then(Value::as_array)
            .expect("tools array");
        assert_eq!(tools.len(), 1);
        let tool_obj = &tools[0];
        assert!(
            tool_obj.get("strict").is_none(),
            "strict field must be omitted from Codex tool definitions, got {tool_obj}"
        );
    }

    #[test]
    fn build_request_sets_reasoning_only_on_reasoning_models() {
        let ctx = Context::new("hello");
        let req_non = build_request(
            &fake_model("gpt-5.1", false),
            &ctx,
            &StreamOptions::default(),
            &ThinkingLevel::Medium,
        );
        assert!(req_non.reasoning.is_none());
        assert!(req_non.include.is_empty());

        let req_yes = build_request(
            &fake_model("gpt-5.1", true),
            &ctx,
            &StreamOptions::default(),
            &ThinkingLevel::Medium,
        );
        let r = req_yes.reasoning.expect("reasoning set");
        assert!(matches!(r.effort, Some(ReasoningEffort::Medium)));
        assert_eq!(
            req_yes.include,
            vec![ResponseIncludable::ReasoningEncryptedContent]
        );
    }

    #[test]
    fn friendly_message_for_usage_limit_with_plan_and_resets_at_envelope() {
        let now_secs = i64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        )
        .unwrap();
        let resets = now_secs + 17 * 60;
        let body = format!(
            r#"{{"error":{{"code":"usage_limit_reached","plan_type":"Pro","resets_at":{resets}}}}}"#
        );
        let friendly = friendly_codex_message(Some("usage_limit_reached"), None, 429, &body)
            .expect("friendly message");
        assert!(friendly.starts_with("You have hit your ChatGPT usage limit"));
        assert!(friendly.contains("(pro plan)"));
        // Allow for rounding to drop a minute either side of 17.
        assert!(
            friendly.contains("16 min") || friendly.contains("17 min"),
            "expected ~17-minute reset, got: {friendly}"
        );
    }

    #[test]
    fn friendly_message_for_429_without_specific_code() {
        let friendly = friendly_codex_message(None, None, 429, "{}").expect("friendly message");
        assert_eq!(friendly, "You have hit your ChatGPT usage limit.");
    }

    #[test]
    fn friendly_message_skipped_for_non_usage_errors() {
        assert!(friendly_codex_message(Some("invalid_request_error"), None, 400, "{}").is_none());
        assert!(friendly_codex_message(None, None, 500, "boom").is_none());
    }

    #[test]
    fn classify_codex_client_error_overlays_friendly_message_on_429() {
        let err = ClientError::ApiError {
            error: ApiError {
                message: r#"{"error":{"code":"usage_limit_reached"}}"#.into(),
                r#type: None,
                param: None,
                code: Some("usage_limit_reached".into()),
            },
            http_status: 429,
            retry_after: None,
        };
        let classified = classify_codex_client_error(&err);
        assert_eq!(classified.category, ErrorCategory::RateLimit);
        assert!(
            classified
                .message
                .starts_with("You have hit your ChatGPT usage limit")
        );
    }

    #[test]
    fn minutes_until_at_rounds_to_nearest_minute() {
        // Exact multiples, the rounding boundary (29s down, 30s up), and
        // a past timestamp (floored at 0), all without the wall clock.
        let now = 1_000_000;
        assert_eq!(minutes_until_at(now + 17 * 60, now), 17);
        assert_eq!(minutes_until_at(now + 16 * 60 + 29, now), 16);
        assert_eq!(minutes_until_at(now + 16 * 60 + 30, now), 17);
        assert_eq!(minutes_until_at(now - 5 * 60, now), 0);
    }

    #[test]
    fn normalize_codex_event_rewrites_legacy_response_done_to_completed() {
        let raw = serde_json::json!({
            "type": "response.done",
            "response": {
                "id": "resp_1",
                "object": "response",
                "created_at": 0.0,
                "model": "gpt-5.1",
                "output": [],
                "parallel_tool_calls": true,
                "tools": [],
                "status": "completed",
            },
            "sequence_number": 1,
        });
        let event = serde_json::from_value::<ResponseStreamEvent>(raw).expect("parse Other");
        let normalized = normalize_codex_event(event);
        match normalized {
            ResponseStreamEvent::ResponseCompleted { response, .. } => {
                assert_eq!(response.id, "resp_1");
                assert_eq!(response.status, Some(ResponseStatus::Completed));
            }
            other => panic!("expected ResponseCompleted, got {other:?}"),
        }
    }

    #[test]
    fn normalize_codex_event_leaves_typed_response_incomplete_for_shared_state() {
        let raw = serde_json::json!({
            "type": "response.incomplete",
            "response": {
                "id": "resp_2",
                "object": "response",
                "created_at": 0.0,
                "model": "gpt-5.1",
                "output": [],
                "parallel_tool_calls": true,
                "tools": [],
            },
            "sequence_number": 1,
        });
        let event = serde_json::from_value::<ResponseStreamEvent>(raw).expect("parse Other");
        let normalized = normalize_codex_event(event);
        match normalized {
            ResponseStreamEvent::ResponseIncomplete { response, .. } => {
                assert_eq!(response.status, None);
            }
            other => panic!("expected ResponseIncomplete, got {other:?}"),
        }
    }

    #[test]
    fn codex_terminal_tier_pricing_table() {
        use OpenAIServiceTier::{Auto, Default, Fast, Flex, Priority, Scale};

        let half = (1.0, 2.0, 0.5, 0.0, 3.5);
        let standard = (2.0, 4.0, 1.0, 0.0, 7.0);
        let double = (4.0, 8.0, 2.0, 0.0, 14.0);
        let two_and_a_half = (5.0, 10.0, 2.5, 0.0, 17.5);
        let cases = [
            PricingCase {
                name: "fast echo aliases priority estimate",
                model_id: "gpt-5.5",
                requested_tier: Some(ServiceTier::Priority),
                server_tier: Some(Fast),
                expected_cost: two_and_a_half,
            },
            PricingCase {
                name: "default echo overrides flex request",
                model_id: "gpt-5.5",
                requested_tier: Some(ServiceTier::Flex),
                server_tier: Some(Default),
                expected_cost: standard,
            },
            PricingCase {
                name: "default echo overrides priority request",
                model_id: "gpt-5.5",
                requested_tier: Some(ServiceTier::Priority),
                server_tier: Some(Default),
                expected_cost: standard,
            },
            PricingCase {
                name: "default echo without request",
                model_id: "gpt-5.5",
                requested_tier: None,
                server_tier: Some(Default),
                expected_cost: standard,
            },
            PricingCase {
                name: "absent echo and request",
                model_id: "gpt-5.5",
                requested_tier: None,
                server_tier: None,
                expected_cost: standard,
            },
            PricingCase {
                name: "requested flex without echo",
                model_id: "gpt-5.5",
                requested_tier: Some(ServiceTier::Flex),
                server_tier: None,
                expected_cost: half,
            },
            PricingCase {
                name: "requested priority without echo",
                model_id: "gpt-5.5",
                requested_tier: Some(ServiceTier::Priority),
                server_tier: None,
                expected_cost: two_and_a_half,
            },
            PricingCase {
                name: "explicit flex without request",
                model_id: "gpt-5.5",
                requested_tier: None,
                server_tier: Some(Flex),
                expected_cost: half,
            },
            PricingCase {
                name: "explicit priority without request",
                model_id: "gpt-5.5",
                requested_tier: None,
                server_tier: Some(Priority),
                expected_cost: two_and_a_half,
            },
            PricingCase {
                name: "explicit priority overrides flex request",
                model_id: "gpt-5.5",
                requested_tier: Some(ServiceTier::Flex),
                server_tier: Some(Priority),
                expected_cost: two_and_a_half,
            },
            PricingCase {
                name: "explicit flex overrides priority request",
                model_id: "gpt-5.5",
                requested_tier: Some(ServiceTier::Priority),
                server_tier: Some(Flex),
                expected_cost: half,
            },
            PricingCase {
                name: "explicit auto overrides priority request",
                model_id: "gpt-5.5",
                requested_tier: Some(ServiceTier::Priority),
                server_tier: Some(Auto),
                expected_cost: standard,
            },
            PricingCase {
                name: "explicit scale overrides priority request",
                model_id: "gpt-5.5",
                requested_tier: Some(ServiceTier::Priority),
                server_tier: Some(Scale),
                expected_cost: standard,
            },
            PricingCase {
                name: "near-match model does not use the gpt-5.5 exception",
                model_id: "gpt-5.5-preview",
                requested_tier: None,
                server_tier: Some(Priority),
                expected_cost: double,
            },
        ];

        for case in cases {
            let mut state = StreamState::new_with(
                API_NAME,
                &pricing_model(case.model_id),
                case.requested_tier,
                CODEX_COST_MULTIPLIER,
                None,
            );
            let _ = state.process(pricing_completed_event(case.model_id, case.server_tier));
            let message = match state.finalize_or_truncate() {
                AssistantMessageEvent::Done {
                    reason: crate::streaming::DoneReason::Stop,
                    message,
                } => message,
                other => panic!("{}: expected completed Stop, got {other:?}", case.name),
            };
            assert_eq!(message.stop_reason, StopReason::Stop, "{}", case.name);
            assert_eq!(
                (
                    message.usage.input,
                    message.usage.output,
                    message.usage.cache_read,
                    message.usage.cache_write,
                ),
                (1_000_000, 1_000_000, 1_000_000, 0),
                "{}: terminal usage categories",
                case.name
            );
            assert_eq!(
                message.usage.total_tokens, 3_000_000,
                "{}: terminal total tokens",
                case.name
            );
            assert_eq!(
                (
                    message.usage.cost.input,
                    message.usage.cost.output,
                    message.usage.cost.cache_read,
                    message.usage.cost.cache_write,
                    message.usage.cost.total,
                ),
                case.expected_cost,
                "{}: terminal cost categories",
                case.name
            );
        }
    }

    #[test]
    fn normalize_codex_event_forwards_terminal_error_into_state_machine() {
        // `error` / `response.failed` pass through unchanged, so only the
        // shared state machine decides that they are terminal.
        let event = ResponseStreamEvent::Error {
            code: Some("rate_limit_exceeded".into()),
            message: "slow down".into(),
            sequence_number: 1,
        };
        assert!(matches!(
            normalize_codex_event(event),
            ResponseStreamEvent::Error { .. }
        ));
    }

    #[test]
    fn normalize_codex_event_forwards_unknown_other_events() {
        let value = serde_json::json!({"type": "response.unknown_event", "sequence_number": 1});
        let event = ResponseStreamEvent::Other(value.clone());
        let normalized = normalize_codex_event(event);
        match normalized {
            ResponseStreamEvent::Other(v) => assert_eq!(v, value),
            other => panic!("expected Other, got {other:?}"),
        }
    }

    #[test]
    fn replay_stream_without_completed_is_truncated_transient_error() {
        let text_delta: ResponseStreamEvent = serde_json::from_value(serde_json::json!({
            "type": "response.output_text.delta",
            "delta": "partial",
            "item_id": "item_1",
            "output_index": 0,
            "content_index": 0,
            "sequence_number": 1,
        }))
        .expect("parse output_text.delta");
        let completed: ResponseStreamEvent = serde_json::from_value(serde_json::json!({
            "type": "response.completed",
            "response": {
                "id": "resp_1",
                "object": "response",
                "created_at": 0.0,
                "model": "gpt-5.1",
                "output": [],
                "parallel_tool_calls": true,
                "tools": [],
                "status": "completed",
            },
            "sequence_number": 2,
        }))
        .expect("parse response.completed");

        let model = fake_model("gpt-5.1", false);

        // Stream drops after a text delta but before `response.completed`.
        let truncated = replay_sse_events(&model, [text_delta.clone()], None);
        assert_eq!(truncated.stop_reason, StopReason::Error);
        assert_eq!(
            truncated.error.as_ref().map(|e| e.category),
            Some(ErrorCategory::Transient),
        );

        // Positive control: the closing lifecycle event yields `Done`.
        let complete = replay_sse_events(&model, [text_delta, completed], None);
        assert_eq!(complete.stop_reason, StopReason::Stop);
        assert!(complete.error.is_none());
    }

    #[tokio::test]
    async fn run_stream_emits_auth_error_when_api_key_missing() {
        let model = fake_model("gpt-5.1", false);
        let ctx = Context::new("hi");
        let options = StreamOptions::default();
        let mut stream = OpenAiCodexResponsesProvider::default().stream(&model, &ctx, &options);
        while stream.next().await.is_some() {}
        let final_message = stream.result().await;
        assert_eq!(final_message.stop_reason, StopReason::Error);
        let err = final_message.error.expect("error populated");
        assert_eq!(err.category, ErrorCategory::Auth);
        assert!(err.message.contains("OAuth access token"));
    }

    #[tokio::test]
    async fn run_stream_emits_auth_error_when_jwt_lacks_account_id() {
        let model = fake_model("gpt-5.1", false);
        let ctx = Context::new("hi");
        // Valid-looking JWT but no account id claim.
        let token = make_jwt(&serde_json::json!({"sub": "missing-claim"}));
        let options = StreamOptions {
            api_key: Some(token),
            ..Default::default()
        };
        let mut stream = OpenAiCodexResponsesProvider::default().stream(&model, &ctx, &options);
        while stream.next().await.is_some() {}
        let final_message = stream.result().await;
        assert_eq!(final_message.stop_reason, StopReason::Error);
        let err = final_message.error.expect("error populated");
        assert_eq!(err.category, ErrorCategory::Auth);
        assert!(err.message.contains("chatgpt_account_id"));
    }

    #[test]
    fn to_codex_tool_emits_no_strict_field() {
        let tool = ToolDefinition {
            input_format: None,
            name: "x".into(),
            description: "d".into(),
            parameters: serde_json::json!({}),
        };
        let codex_tool = to_codex_tool(&tool);
        match codex_tool {
            ResponseTool::Function { strict, .. } => assert!(strict.is_none()),
            _ => panic!("expected ResponseTool::Function"),
        }
    }

    // Suppress unused-warning fallout from optional dependencies.
    #[test]
    fn assistant_message_field_accessors_compile() {
        let mut m = UnifiedAssistantMessage::empty();
        m.api = API_NAME.into();
        m.content.push(AssistantContent::Text(TextContent {
            text: "hi".into(),
            text_signature: None,
        }));
        m.content.push(AssistantContent::ToolCall(ToolCall {
            is_raw: false,
            id: "call|item".into(),
            name: "x".into(),
            arguments: Value::Null,
        }));
        assert_eq!(m.content.len(), 2);
        // MessagePhase / ApiErrorResponse imports kept alive.
        let _phase: Option<MessagePhase> = None;
    }
}
