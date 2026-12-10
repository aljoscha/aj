//! OpenAI Chat Completions API provider.
//!
//! Implements the unified [`Provider`] trait against OpenAI's
//! `POST /chat/completions` streaming endpoint.
//!
//! Per-call HTTP options (auth, base URL, reasoning effort,
//! tool choice) are derived from the per-call [`ModelInfo`] and
//! [`StreamOptions`] so the same instance can serve any number of
//! concurrent requests.
//!
//! Reasoning is **one-way** on this provider: streaming
//! `delta.reasoning_content` is captured into a [`ThinkingContent`]
//! block so the UI can render it live, but earlier thinking blocks
//! are dropped on outbound requests because the public Chat
//! Completions API does not accept reasoning content on input.
//! Multi-turn reasoning continuity requires the OpenAI Responses
//! provider instead.

use std::collections::HashMap;

use futures::StreamExt;
use openai_sdk::client::Client;
use openai_sdk::types::chat_completions::{
    ChatCompletionRequestMessage, ChatCompletionTextContent, ChatCompletionUserContent,
    ChatCompletionUserContentPart, CreateChatCompletionRequest, CreateChatCompletionStreamResponse,
    FinishReason, FunctionChoice, FunctionDefinition, ImageUrl, StreamOptions as ChatStreamOptions,
    Tool as ChatTool, ToolCall as ChatToolCall, ToolChoice as ChatToolChoice, Usage as ChatUsage,
};
use openai_sdk::types::common::{ReasoningEffort, ServiceTier as OpenAIServiceTier};
use serde_json::Value;

use crate::cancel::{SelectOutcome, select_cancel};
use crate::errors::classify_openai_finish_reason;
use crate::openai::errors::{account_for_client_error, classify_client_error};
use crate::openai::responses::{
    effective_service_tier, finalize_usage, map_verbosity, responses_cost_multiplier, served_speed,
    tier_pricing,
};
use crate::partial_json::parse_streaming_json;
use crate::provider::{HttpClient, Provider};
use crate::registry::{
    ModelCost, ModelInfo, SpeedMode, supports_verbosity, validate_thinking_level,
};
use crate::streaming::{
    AssistantMessageEvent, AssistantMessageEventStream, DoneReason, ErrorReason,
};
use crate::transform::transform_messages;
use crate::types::{
    AssistantContent, AssistantError, AssistantMessage, Context, ErrorCategory, ImageContent,
    Message, SimpleStreamOptions, StopReason, StreamOptions, TextContent, ThinkingContent,
    ThinkingLevel, ToolCall, ToolChoice, ToolDefinition, ToolResultMessage, Usage, UserContent,
    UserMessage,
};

/// `api` field reported on assistant messages produced by this provider.
const API_NAME: &str = "openai-completions";

/// Provider with a reusable HTTP transport for the OpenAI Chat Completions API.
#[derive(Default)]
pub struct OpenAiCompletionsProvider {
    http: HttpClient,
}

impl Provider for OpenAiCompletionsProvider {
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
            HttpClient::clone(&self.http),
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
            HttpClient::clone(&self.http),
        )
    }
}

// ---------------------------------------------------------------------------
// Stream entry point
// ---------------------------------------------------------------------------

/// Build the stream handle synchronously and spawn a tokio task that drives
/// the underlying SSE response. The task owns its own clone of the stream
/// handle and pushes events as they arrive.
fn spawn_stream(
    model: ModelInfo,
    context: Context,
    options: StreamOptions,
    reasoning: ThinkingLevel,
    http: HttpClient,
) -> AssistantMessageEventStream {
    let stream = AssistantMessageEventStream::new();
    let producer = stream.clone();
    tokio::spawn(async move {
        run_stream(producer.clone(), model, context, options, reasoning, http).await;
        // Safety net: if `run_stream` exited without emitting a terminal
        // event the stream would otherwise hang. `end()` is a no-op once
        // a terminal event has been pushed.
        producer.end();
    });
    stream
}

/// Drive a single inference call. On any pre-stream failure (auth, request
/// shape, network setup) emits a synthetic [`AssistantMessageEvent::Error`]
/// onto the stream so callers always observe a terminal event.
async fn run_stream(
    producer: AssistantMessageEventStream,
    model: ModelInfo,
    context: Context,
    options: StreamOptions,
    reasoning: ThinkingLevel,
    http: HttpClient,
) {
    if let Err(err) =
        run_stream_inner(&producer, &model, &context, &options, &reasoning, &http).await
    {
        producer.push(error_message(&model, None, err));
    }
}

/// Inner entrypoint that returns `Err(AssistantError)` on pre-stream
/// failures (so the outer task can surface them as a uniform `Error`
/// event) and `Ok(())` once the SSE stream has been fully consumed
/// and a terminal event has been pushed.
///
/// Honours [`StreamOptions::cancel`] before work begins, during credential
/// resolution and the HTTP handshake, and around every `sse.next()` poll.
/// On cancel the running [`StreamState::partial`] is projected onto an
/// [`AssistantMessageEvent::aborted`] event so
/// consumers see a normal terminal event carrying whatever deltas
/// had arrived.
async fn run_stream_inner(
    producer: &AssistantMessageEventStream,
    model: &ModelInfo,
    context: &Context,
    options: &StreamOptions,
    reasoning: &ThinkingLevel,
    http: &HttpClient,
) -> Result<(), AssistantError> {
    if let Some(token) = options.cancel.as_ref()
        && token.is_cancelled()
    {
        producer.push(AssistantMessageEvent::aborted(empty_partial(model, None)));
        return Ok(());
    }

    if let Some(tool) = context.tools.iter().find(|t| t.input_format.is_some()) {
        return Err(AssistantError::new(
            ErrorCategory::InvalidRequest,
            format!(
                "{} does not support raw-source tool declarations ({})",
                model.api, tool.name
            ),
        ));
    }
    crate::provider::validate_tools(model, context)?;

    let credential =
        match select_cancel(options.cancel.as_ref(), options.resolve_api_key()).await {
            SelectOutcome::Ready(result) => result,
            SelectOutcome::Cancelled => {
                producer.push(AssistantMessageEvent::aborted(empty_partial(model, None)));
                return Ok(());
            }
        }
        .map_err(|err| {
            AssistantError::new(
                ErrorCategory::Auth,
                format!("openai-completions provider: {err}"),
            )
        })?;

    // Reject a thinking level the model can't honour before building
    // the request: aj sends the chosen effort verbatim.
    if let Err(msg) = validate_thinking_level(model, reasoning) {
        return Err(AssistantError::new(ErrorCategory::InvalidRequest, msg));
    }

    let base_url = (!model.base_url.is_empty()).then(|| model.base_url.clone());
    let client = Client::with_http_client(
        base_url,
        credential.key,
        http.get_or_init(reqwest::Client::new).clone(),
    );
    let request = build_request(model, context, options, reasoning);

    if let Some(cb) = options.on_payload.as_ref() {
        match serde_json::to_value(&request) {
            Ok(body) => cb.call(&body),
            Err(err) => tracing::warn!("on_payload serialization failed: {err}"),
        }
    }

    let mut state = StreamState::new_with_account(model, credential.account.clone());
    state.requested_tier = request.service_tier.clone();
    let mut sse = match select_cancel(
        options.cancel.as_ref(),
        client.chat_completions_stream(request),
    )
    .await
    {
        SelectOutcome::Ready(Ok(sse)) => sse,
        SelectOutcome::Ready(Err(err)) => {
            let account = account_for_client_error(&err, credential.account.as_deref());
            producer.push(error_message(model, account, classify_client_error(&err)));
            return Ok(());
        }
        SelectOutcome::Cancelled => {
            producer.push(state.cancelled());
            return Ok(());
        }
    };

    loop {
        match select_cancel(options.cancel.as_ref(), sse.next()).await {
            SelectOutcome::Ready(Some(Ok(chunk))) => {
                for ev in state.process(chunk) {
                    producer.push(ev);
                }
                if state.ready_after_trailing_usage() {
                    break;
                }
            }
            SelectOutcome::Ready(Some(Err(err))) => {
                producer.push(state.client_failed(classify_client_error(&err)));
                return Ok(());
            }
            // EOF after a finish but before trailing usage still completes
            // from that finish. EOF without one remains a truncation.
            SelectOutcome::Ready(None) => break,
            SelectOutcome::Cancelled => {
                producer.push(state.cancelled());
                return Ok(());
            }
        }
    }

    // A clean stream carries a `finish_reason` chunk before closing. If
    // the byte stream ends without one, `finalize_or_truncate` emits a
    // retryable transient `Error` rather than a bogus `Done`.
    producer.push(state.finalize_or_truncate());
    Ok(())
}

/// Build a terminal partial for an exit before streaming state exists.
///
/// `account` is what the credential resolution reported. `None` is the
/// exit that happens before any resolution: nothing served, which is
/// what an absent account means. No pricing step is needed: usage is all
/// zeros, so the invariant every other exit seals for holds here for
/// free.
fn empty_partial(model: &ModelInfo, account: Option<&str>) -> AssistantMessage {
    let mut partial = AssistantMessage::empty();
    partial.api = API_NAME.to_string();
    partial.provider = model.provider.clone();
    partial.model = model.id.clone();
    partial.account = account.map(str::to_string);
    partial
}

/// Build a terminal error when no provider terminal can be used.
///
/// `account` is present once an upstream request used the resolved
/// credential. Local failures before that request leave it absent.
fn error_message(
    model: &ModelInfo,
    account: Option<&str>,
    error: AssistantError,
) -> AssistantMessageEvent {
    let mut partial = empty_partial(model, account);
    partial.stop_reason = StopReason::Error;
    partial.error = Some(error);
    AssistantMessageEvent::Error {
        reason: ErrorReason::Error,
        error: partial,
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
) -> CreateChatCompletionRequest {
    let mut messages = Vec::new();
    if let Some(prompt) = context.system_prompt.as_deref()
        && !prompt.is_empty()
    {
        messages.push(build_system_message(model, prompt));
    }
    // rewrite the history for cross-provider replay before
    // serializing into Chat Completions request messages.
    let transformed = transform_messages(&context.messages, model);
    convert_messages(&transformed, &mut messages);

    let tools: Vec<ChatTool> = context.tools.iter().map(to_chat_tool).collect();
    let tool_choice = to_chat_tool_choice(options.tool_choice.as_ref(), !tools.is_empty());

    // temperature is set normally even when reasoning is on
    // (unlike Anthropic, where extended thinking conflicts with it).
    let temperature = options.temperature;

    // Map our `max_tokens` onto the API's `max_completion_tokens`.
    // OpenAI's `max_tokens` is deprecated, and reasoning models reject
    // it in favor of the new field. Clamp to `u32::MAX` defensively;
    // catalog values stay well below that ceiling.
    let max_completion_tokens = options
        .max_tokens
        .map(|t| u32::try_from(t).unwrap_or(u32::MAX));

    let reasoning_effort = if model.reasoning {
        // We send the requested effort verbatim; `off` reaches here only
        // for a model whose vocabulary includes it (validated above), so
        // it maps to an explicit `reasoning_effort: "none"`.
        Some(map_reasoning_effort(reasoning))
    } else {
        // Non-reasoning models reject the field entirely.
        None
    };

    #[allow(deprecated)]
    let mut request = CreateChatCompletionRequest {
        model: model.id.clone(),
        messages,
        max_completion_tokens,
        max_tokens: None,
        temperature,
        top_p: None,
        n: None,
        presence_penalty: None,
        frequency_penalty: None,
        logit_bias: None,
        response_format: None,
        stop: None,
        stream: Some(true),
        // request usage in streaming so we can populate `Usage`.
        stream_options: Some(ChatStreamOptions {
            include_usage: Some(true),
            include_obfuscation: None,
        }),
        tools,
        tool_choice,
        parallel_tool_calls: None,
        functions: Vec::new(),
        function_call: None,
        logprobs: None,
        top_logprobs: None,
        modalities: None,
        audio: None,
        reasoning_effort,
        verbosity: options
            .verbosity
            .or(model.default_verbosity)
            .filter(|_| supports_verbosity(model))
            .map(map_verbosity),
        prediction: None,
        seed: None,
        // explicitly send `store: false` so conversations are
        // never persisted server-side, even if the API default changes.
        store: Some(false),
        web_search_options: None,
        metadata: None,
        user: None,
        safety_identifier: None,
        prompt_cache_key: None,
        prompt_cache_retention: None,
        service_tier: effective_service_tier(model, options, false),
    };

    // String metadata is the only kind Chat Completions accepts; drop
    // anything non-string in the per-call `metadata` map.
    if let Some(extra) = options.metadata.as_ref() {
        let filtered: HashMap<String, String> = extra
            .iter()
            .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
            .collect();
        if !filtered.is_empty() {
            request.metadata = Some(filtered);
        }
    }

    request
}

/// Build the system / developer message for the request.
///
/// reasoning-capable models receive the prompt as a `developer`
/// message (consistent with OpenAI's GPT-5 / o-series convention);
/// everything else takes the classic `system` slot.
fn build_system_message(model: &ModelInfo, prompt: &str) -> ChatCompletionRequestMessage {
    if model.reasoning {
        ChatCompletionRequestMessage::developer(prompt.to_string())
    } else {
        ChatCompletionRequestMessage::system(prompt.to_string())
    }
}

// ---------------------------------------------------------------------------
// Message conversion
// ---------------------------------------------------------------------------

/// Project the unified message log onto Chat Completions request messages.
///
/// Tool results emit a `tool` message followed by a synthetic `user`
/// message carrying any image parts (the API doesn't accept images
/// inside `tool` content). Empty assistant messages — typically the
/// residue of an aborted prior stream — are dropped because the API
/// rejects assistant messages that are entirely empty.
fn convert_messages(messages: &[Message], out: &mut Vec<ChatCompletionRequestMessage>) {
    for msg in messages {
        match msg {
            Message::User(u) => {
                out.push(convert_user_message(u));
            }
            Message::Assistant(a) => {
                if let Some(m) = convert_assistant_message(a) {
                    out.push(m);
                }
            }
            Message::ToolResult(tr) => {
                let (tool_msg, image_followup) = convert_tool_result(tr);
                out.push(tool_msg);
                if let Some(followup) = image_followup {
                    out.push(followup);
                }
            }
        }
    }
}

fn convert_user_message(m: &UserMessage) -> ChatCompletionRequestMessage {
    let parts: Vec<ChatCompletionUserContentPart> =
        m.content.iter().map(user_content_to_part).collect();
    let content = if parts.iter().all(is_text_part) {
        // All-text messages serialize as the cheaper `string` shape so the
        // wire matches what most callers expect.
        let combined = parts
            .iter()
            .filter_map(|p| match p {
                ChatCompletionUserContentPart::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("");
        ChatCompletionUserContent::String(combined)
    } else {
        ChatCompletionUserContent::Array(parts)
    };
    ChatCompletionRequestMessage::User {
        content,
        name: None,
    }
}

fn user_content_to_part(c: &UserContent) -> ChatCompletionUserContentPart {
    match c {
        UserContent::Text(t) => ChatCompletionUserContentPart::Text {
            text: t.text.clone(),
        },
        UserContent::Image(img) => ChatCompletionUserContentPart::ImageUrl {
            image_url: ImageUrl {
                url: format!("data:{};base64,{}", img.mime_type, img.data),
                detail: None,
            },
        },
    }
}

fn is_text_part(p: &ChatCompletionUserContentPart) -> bool {
    matches!(p, ChatCompletionUserContentPart::Text { .. })
}

/// Translate an [`AssistantMessage`] into a Chat Completions
/// `assistant` message.
///
/// thinking blocks are dropped (reasoning is not accepted on
/// input here), tool calls flatten into the `tool_calls` array, and
/// text blocks concatenate into a single string. Returns `None` when
/// the assistant message carries no text and no tool calls — empty
/// assistant messages get rejected by the API.
fn convert_assistant_message(m: &AssistantMessage) -> Option<ChatCompletionRequestMessage> {
    let mut text_buf = String::new();
    let mut tool_calls: Vec<ChatToolCall> = Vec::new();

    for block in &m.content {
        match block {
            AssistantContent::Text(t) => text_buf.push_str(&t.text),
            AssistantContent::Thinking(_) => {
                // Dropped on outbound
            }
            AssistantContent::ToolCall(tc) => {
                tool_calls.push(ChatToolCall::Function {
                    id: tc.id.clone(),
                    function: openai_sdk::types::chat_completions::FunctionCall {
                        name: tc.name.clone(),
                        arguments: tc.json_arguments().to_string(),
                    },
                });
            }
        }
    }

    if text_buf.is_empty() && tool_calls.is_empty() {
        return None;
    }

    let content = if text_buf.is_empty() {
        None
    } else {
        Some(text_buf)
    };
    Some(ChatCompletionRequestMessage::Assistant {
        content,
        refusal: None,
        tool_calls,
        audio: None,
        name: None,
    })
}

/// Translate a [`ToolResultMessage`] into a `tool` message plus an
/// optional `user` follow-up carrying any image parts.
///
/// Chat Completions' `tool` role only accepts text, so image
/// attachments from the tool ride along as a subsequent `user` message.
fn convert_tool_result(
    t: &ToolResultMessage,
) -> (
    ChatCompletionRequestMessage,
    Option<ChatCompletionRequestMessage>,
) {
    let mut text_buf = String::new();
    let mut image_parts: Vec<ChatCompletionUserContentPart> = Vec::new();

    for c in &t.content {
        match c {
            UserContent::Text(text) => text_buf.push_str(&text.text),
            UserContent::Image(img) => {
                image_parts.push(user_content_to_part(&UserContent::Image(ImageContent {
                    data: img.data.clone(),
                    mime_type: img.mime_type.clone(),
                })))
            }
        }
    }

    // Tool messages are required to have non-empty content. Surface the
    // error case so the model still has *something* to react to.
    if text_buf.is_empty() {
        text_buf = if t.is_error {
            "[tool returned an error with no text payload]".to_string()
        } else {
            "[tool returned no text]".to_string()
        };
    }

    let tool_msg = ChatCompletionRequestMessage::Tool {
        content: ChatCompletionTextContent::String(text_buf),
        tool_call_id: t.tool_call_id.clone(),
    };

    let image_followup = if image_parts.is_empty() {
        None
    } else {
        Some(ChatCompletionRequestMessage::User {
            content: ChatCompletionUserContent::Array(image_parts),
            name: None,
        })
    };

    (tool_msg, image_followup)
}

// ---------------------------------------------------------------------------
// Public round-trip helpers
// ---------------------------------------------------------------------------

/// Project an [`AssistantMessage`] onto the Chat Completions request item
/// shape — the [`ChatCompletionRequestMessage::Assistant`] entry that
/// gets sent as part of `messages[]` on a follow-up request.
///
/// Serialize side of the round-trip invariant for
/// `openai-completions`. Same projection the provider uses internally
/// when building a request body, exposed publicly so the round-trip
/// test suite (and any future caller that wants a single assistant message
/// materialized into its wire form) can reach it directly.
///
/// Behaviour follows:
///
/// - Text blocks concatenate into the single `content` string the API
///   accepts.
/// - Thinking blocks are dropped — the public Chat Completions endpoint
///   does not accept `reasoning_content` on input, so reasoning is in
///   the deliberately-not-preserved set for this provider.
/// - Tool calls flatten into the `tool_calls` array, with each block's
///   JSON [`Value`] arguments serialized to a string per the wire shape.
///
/// Returns `None` when the assistant message carries no text and no tool
/// calls — empty assistant messages are rejected by the API. Callers
/// projecting a streamed message that has at least one block can rely
/// on `Some(...)`; the streaming parser never produces empty messages
/// once any delta has arrived.
#[cfg(any(test, feature = "test-support"))]
pub fn assistant_message_to_request_item(
    message: &AssistantMessage,
) -> Option<ChatCompletionRequestMessage> {
    convert_assistant_message(message)
}

/// Inverse of [`assistant_message_to_request_item`]: parse a Chat
/// Completions `messages[]` entry whose role is `assistant` back into a
/// unified [`AssistantMessage`].
///
/// Parse side of the round-trip invariant for
/// `openai-completions` — symmetric to the streaming state machine in
/// [`StreamState`], because Chat Completions' request and response
/// assistant content share shapes one-for-one. The mapping
/// preserved here:
///
/// - `content` (`Option<String>`) → [`AssistantContent::Text`] when
///   non-empty.
/// - `refusal` → another [`AssistantContent::Text`] block, matching the
///   streaming parser's treatment of `delta.refusal` (the unified shape
///   does not carry a separate refusal channel).
/// - `tool_calls` → [`AssistantContent::ToolCall`], one per entry, in
///   array order. The wire `function.arguments` string is parsed as
///   strict JSON first, with `parse_streaming_json` as a fallback so
///   a malformed prior message still yields a structured `Value` rather
///   than failing the parse.
///
/// Reasoning is intentionally not represented on the request side and
/// therefore not recovered here.
///
/// Non-`Assistant` variants (`User`, `System`, `Tool`, `Developer`)
/// produce an empty `AssistantMessage`; the role is taken on faith,
/// matching [`crate::anthropic::provider::parse_assistant_request_item`].
#[cfg(any(test, feature = "test-support"))]
pub fn parse_assistant_request_item(item: &ChatCompletionRequestMessage) -> AssistantMessage {
    let mut out = AssistantMessage::empty();
    out.api = API_NAME.to_string();
    if let ChatCompletionRequestMessage::Assistant {
        content,
        refusal,
        tool_calls,
        ..
    } = item
    {
        if let Some(text) = content.as_deref()
            && !text.is_empty()
        {
            out.content.push(AssistantContent::Text(TextContent {
                text: text.to_string(),
                text_signature: None,
            }));
        }
        if let Some(text) = refusal.as_deref()
            && !text.is_empty()
        {
            // Refusals on the wire surface as text in the unified shape;
            // this matches the streaming parser's handling of
            // `delta.refusal`, which routes through `handle_text_delta`.
            out.content.push(AssistantContent::Text(TextContent {
                text: text.to_string(),
                text_signature: None,
            }));
        }
        for tc in tool_calls {
            match tc {
                ChatToolCall::Function { id, function } => {
                    let arguments: Value = if function.arguments.is_empty() {
                        Value::Object(serde_json::Map::new())
                    } else {
                        serde_json::from_str(&function.arguments)
                            .unwrap_or_else(|_| parse_streaming_json(&function.arguments))
                    };
                    out.content.push(AssistantContent::ToolCall(ToolCall {
                        is_raw: false,
                        id: id.clone(),
                        name: function.name.clone(),
                        arguments,
                    }));
                }
                // Custom tools are out of the agent's tool surface; drop
                // them, matching the request-build side which only ever
                // emits function tools.
                ChatToolCall::Custom { .. } => {}
            }
        }
    }
    out
}

/// Replay a sequence of pre-decoded Chat Completions stream chunks
/// through the provider's streaming state machine and return the
/// finalized [`AssistantMessage`].
///
/// Mirror of [`crate::anthropic::provider::replay_sse_events`] in
/// shape; the fixture-based round-trip suite uses this to turn captured
/// SSE wire dumps into unified messages without spinning up a real HTTP
/// client. Surfaced under the `test-support` feature so those tests share
/// the exact same parse path the live provider does.
#[cfg(any(test, feature = "test-support"))]
pub fn replay_sse_events(
    model: &ModelInfo,
    events: impl IntoIterator<Item = CreateChatCompletionStreamResponse>,
) -> AssistantMessage {
    let mut state = StreamState::new(model);
    for chunk in events {
        // We deliberately discard the per-chunk events: the round-trip
        // suite only cares about the finalized terminal message, and
        // `finalize_or_truncate` rebuilds it from the running snapshot
        // (and classifies a terminal-less dump as a truncation error,
        // mirroring the live provider).
        let _ = state.process(chunk);
    }
    match state.finalize_or_truncate() {
        AssistantMessageEvent::Done { message, .. }
        | AssistantMessageEvent::Error { error: message, .. } => message,
        other => panic!("StreamState::finalize returned non-terminal event: {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Tools / tool choice
// ---------------------------------------------------------------------------

fn to_chat_tool(tool: &ToolDefinition) -> ChatTool {
    ChatTool::Function {
        function: FunctionDefinition {
            name: tool.name.clone(),
            description: Some(tool.description.clone()),
            parameters: tool.parameters.clone(),
            // hardcodes `strict: false` — strict mode rejects
            // many of our tool schemas (open-ended object shapes).
            strict: Some(false),
        },
    }
}

fn to_chat_tool_choice(choice: Option<&ToolChoice>, has_tools: bool) -> Option<ChatToolChoice> {
    match choice {
        None => None,
        // The API rejects every flavor of tool_choice when no tools
        // were declared — match Anthropic's behavior and omit the
        // field rather than send something the server will refuse.
        _ if !has_tools => None,
        Some(ToolChoice::Auto) => Some(ChatToolChoice::String("auto".to_string())),
        Some(ToolChoice::None) => Some(ChatToolChoice::String("none".to_string())),
        Some(ToolChoice::Required) => Some(ChatToolChoice::String("required".to_string())),
        Some(ToolChoice::Tool { name }) => Some(ChatToolChoice::Object {
            r#type: "function".to_string(),
            function: FunctionChoice { name: name.clone() },
        }),
    }
}

// ---------------------------------------------------------------------------
// Reasoning effort
// ---------------------------------------------------------------------------

/// Map the unified [`ThinkingLevel`] onto the OpenAI `reasoning_effort`
/// enum, one wire value per rung.
///
/// [`ThinkingLevel::Off`] maps to `none`. This is only reached for a
/// model whose vocabulary advertises off (enforced by
/// [`validate_thinking_level`]), so we never send `none` to a model that
/// rejects it.
fn map_reasoning_effort(level: &ThinkingLevel) -> ReasoningEffort {
    match level {
        ThinkingLevel::Off => ReasoningEffort::None,
        ThinkingLevel::Minimal => ReasoningEffort::Minimal,
        ThinkingLevel::Low => ReasoningEffort::Low,
        ThinkingLevel::Medium => ReasoningEffort::Medium,
        ThinkingLevel::High => ReasoningEffort::High,
        ThinkingLevel::XHigh => ReasoningEffort::XHigh,
        ThinkingLevel::Max => ReasoningEffort::Max,
    }
}

// ---------------------------------------------------------------------------
// Stream state machine
// ---------------------------------------------------------------------------

/// Per-content-block routing state. We thread incoming deltas to the
/// matching slot in the running `partial.content` vector by wire role:
/// the API sends content (text), reasoning_content (thinking), and
/// tool_calls separately, but our unified model sequences them as a
/// single `Vec<AssistantContent>`.
struct StreamState {
    /// Running snapshot of the assistant message; cloned into every
    /// emitted event.
    partial: AssistantMessage,
    /// Whether `Start` has been emitted yet.
    started: bool,
    /// Index of the in-progress `Text` block within `partial.content`,
    /// if any. Reset to `None` on `TextEnd` (next text delta opens a
    /// new block — though in practice Chat Completions only emits one
    /// text block per response).
    text_index: Option<usize>,
    /// Index of the in-progress `Thinking` block within
    /// `partial.content`, if any.
    thinking_index: Option<usize>,
    /// Streamed tool calls keyed by the wire `tool_calls[i].index`.
    /// Deltas for one call accumulate into a single slot. Each slot
    /// tracks the cumulative arguments JSON bytes so we can re-parse on
    /// every delta. The wire index is the authoritative, always-present
    /// position of a call within the stream, so it is the primary key.
    ///
    /// `tool_calls_by_id` is a belt-and-suspenders fallback for
    /// OpenAI-compatible backends that don't keep the index stable. The
    /// tool-call `id` arrives only on a call's first delta, so we
    /// resolve by index first and consult the id only when the index
    /// misses an open slot. That recovers the common non-conforming
    /// case, a call whose index shifts to a fresh value across its
    /// deltas, without changing conforming behavior. We deliberately do
    /// not defend against a backend that moves an existing index onto
    /// another open call's slot, or reuses one index for distinct
    /// calls. Both require distrusting the authoritative index, and no
    /// client-side keying recovers them reliably.
    tool_calls: HashMap<i32, ToolCallSlot>,
    /// Maps a seen tool-call `id` to its `tool_calls` key. See
    /// `tool_calls` for why this fallback exists and what it omits.
    tool_calls_by_id: HashMap<String, i32>,
    /// First finish_reason seen across choices. Once set, content and
    /// classification are frozen while a trailing usage chunk may still
    /// update `usage`.
    finish_reason: Option<FinishReason>,
    /// Latest streamed usage — only the last chunk carries the real
    /// totals; replace each time we see one.
    usage: Option<ChatUsage>,
    /// Per-million-token rates for the model, captured at construction.
    /// We keep an owned copy rather than borrowing the `ModelInfo` so the
    /// state machine carries no lifetime tie back to the provider call.
    cost: ModelCost,
    speed_modes: Vec<SpeedMode>,
    requested_tier: Option<OpenAIServiceTier>,
    server_tier: Option<OpenAIServiceTier>,
}

struct ToolCallSlot {
    /// Index into `partial.content`.
    content_index: usize,
    /// Cumulative arguments bytes received so far.
    arguments: String,
}

impl StreamState {
    #[cfg(any(test, feature = "test-support"))]
    fn new(model: &ModelInfo) -> Self {
        Self::new_with_account(model, None)
    }

    /// `account` is the label the credential resolution reported for
    /// this request. Stamped here rather than at an exit so every
    /// terminal message the state produces carries it, the same reason
    /// the cost rates are snapshotted here.
    fn new_with_account(model: &ModelInfo, account: Option<String>) -> Self {
        let mut partial = AssistantMessage::empty();
        partial.api = API_NAME.to_string();
        partial.provider = model.provider.clone();
        partial.model = model.id.clone();
        partial.account = account;
        Self {
            partial,
            started: false,
            text_index: None,
            thinking_index: None,
            tool_calls: HashMap::new(),
            tool_calls_by_id: HashMap::new(),
            finish_reason: None,
            usage: None,
            cost: model.cost.clone(),
            speed_modes: model.speed_modes.clone(),
            requested_tier: None,
            server_tier: None,
        }
    }

    fn process(&mut self, chunk: CreateChatCompletionStreamResponse) -> Vec<AssistantMessageEvent> {
        let mut events = Vec::new();

        if let Some(tier) = chunk.service_tier.as_ref() {
            self.partial.usage.served_speed = served_speed(Some(tier));
            self.server_tier = Some(tier.clone());
        }
        if let Some(usage) = chunk.usage.as_ref() {
            self.usage = Some(usage.clone());
        }

        if !self.started {
            self.started = true;
            self.partial.response_id = Some(chunk.id.clone());
            events.push(AssistantMessageEvent::Start {
                partial: self.partial.clone(),
            });
        }

        // A finish reason is the protocol terminal. Chat keeps polling only
        // because usage arrives in a later chunk, so no later choice may
        // mutate the answer or its classification.
        for choice in chunk.choices {
            if self.finish_reason.is_some() {
                break;
            }

            // Text delta.
            if let Some(text) = choice.delta.content.as_deref()
                && !text.is_empty()
            {
                self.handle_text_delta(text, &mut events);
            }

            // Reasoning delta (alias for `reasoning`/`reasoning_text`
            // captured by the SDK's serde aliases).
            if let Some(thinking) = choice.delta.reasoning_content.as_deref()
                && !thinking.is_empty()
            {
                self.handle_thinking_delta(thinking, &mut events);
            }

            // Refusals come through as text in the unified shape — the
            // model says "I can't do that" the same way regardless of
            // wire-level packaging.
            if let Some(refusal) = choice.delta.refusal.as_deref()
                && !refusal.is_empty()
            {
                self.handle_text_delta(refusal, &mut events);
            }

            // Tool call deltas.
            for tc_delta in &choice.delta.tool_calls {
                self.handle_tool_call_delta(tc_delta, &mut events);
            }

            // Finish reason on this choice closes any in-flight blocks
            // and is captured for the terminal event.
            if let Some(finish) = choice.finish_reason.clone() {
                self.close_open_blocks(&mut events);
                self.finish_reason = Some(finish);
            }
        }

        events
    }

    fn handle_text_delta(&mut self, text: &str, events: &mut Vec<AssistantMessageEvent>) {
        // If a thinking block was open, close it — text following
        // reasoning starts a new block.
        if self.thinking_index.is_some() {
            self.close_thinking(events);
        }

        let content_index = match self.text_index {
            Some(idx) => idx,
            None => {
                let idx = self.partial.content.len();
                self.partial
                    .content
                    .push(AssistantContent::Text(TextContent {
                        text: String::new(),
                        text_signature: None,
                    }));
                self.text_index = Some(idx);
                events.push(AssistantMessageEvent::TextStart {
                    content_index: idx,
                    partial: self.partial.clone(),
                });
                idx
            }
        };

        if let Some(AssistantContent::Text(t)) = self.partial.content.get_mut(content_index) {
            t.text.push_str(text);
        }
        events.push(AssistantMessageEvent::TextDelta {
            content_index,
            delta: text.to_string(),
            partial: self.partial.clone(),
        });
    }

    fn handle_thinking_delta(&mut self, thinking: &str, events: &mut Vec<AssistantMessageEvent>) {
        // Reasoning interleaves before text; if a text block is open
        // we close it first so the order on the wire is preserved.
        if self.text_index.is_some() {
            self.close_text(events);
        }

        let content_index = match self.thinking_index {
            Some(idx) => idx,
            None => {
                let idx = self.partial.content.len();
                self.partial
                    .content
                    .push(AssistantContent::Thinking(ThinkingContent {
                        thinking: String::new(),
                        thinking_signature: None,
                        redacted: false,
                    }));
                self.thinking_index = Some(idx);
                events.push(AssistantMessageEvent::ThinkingStart {
                    content_index: idx,
                    partial: self.partial.clone(),
                });
                idx
            }
        };

        if let Some(AssistantContent::Thinking(t)) = self.partial.content.get_mut(content_index) {
            t.thinking.push_str(thinking);
        }
        events.push(AssistantMessageEvent::ThinkingDelta {
            content_index,
            delta: thinking.to_string(),
            partial: self.partial.clone(),
        });
    }

    fn handle_tool_call_delta(
        &mut self,
        delta: &openai_sdk::types::chat_completions::ToolCallDelta,
        events: &mut Vec<AssistantMessageEvent>,
    ) {
        // Ensure prose blocks are closed before we open a tool call
        // so the unified content order matches user expectation
        // (text → reasoning → tool calls).
        if self.text_index.is_some() {
            self.close_text(events);
        }
        if self.thinking_index.is_some() {
            self.close_thinking(events);
        }

        // Resolve which slot this delta belongs to. The wire index is
        // the authoritative, always-present key, so prefer it. When it
        // misses an open slot, fall back to a previously-seen tool-call
        // id, which recovers a call whose index shifted to a fresh
        // value across its deltas.
        let wire_index = delta.index;
        let key = if self.tool_calls.contains_key(&wire_index) {
            wire_index
        } else if let Some(key) = delta
            .id
            .as_deref()
            .filter(|id| !id.is_empty())
            .and_then(|id| self.tool_calls_by_id.get(id).copied())
        {
            key
        } else {
            wire_index
        };
        let slot = self.tool_calls.entry(key).or_insert_with(|| {
            let content_index = self.partial.content.len();
            self.partial
                .content
                .push(AssistantContent::ToolCall(ToolCall {
                    is_raw: false,
                    id: String::new(),
                    name: String::new(),
                    arguments: Value::Object(serde_json::Map::new()),
                }));
            ToolCallSlot {
                content_index,
                arguments: String::new(),
            }
        });

        let content_index = slot.content_index;
        let mut emit_start = false;
        let mut delta_arg_str: Option<String> = None;
        let mut id_to_register: Option<String> = None;

        if let Some(AssistantContent::ToolCall(tc)) = self.partial.content.get_mut(content_index) {
            // First touch of this slot fixes id and name; either field
            // appearing for the first time signals the block start.
            if let Some(id) = delta.id.as_deref()
                && !id.is_empty()
                && tc.id.is_empty()
            {
                tc.id = id.to_string();
                id_to_register = Some(id.to_string());
                emit_start = true;
            }
            if let Some(func) = delta.function.as_ref() {
                if let Some(name) = func.name.as_deref()
                    && !name.is_empty()
                    && tc.name.is_empty()
                {
                    tc.name = name.to_string();
                    emit_start = true;
                }
                if let Some(args) = func.arguments.as_deref()
                    && !args.is_empty()
                {
                    slot.arguments.push_str(args);
                    tc.arguments = parse_streaming_json(&slot.arguments);
                    delta_arg_str = Some(args.to_string());
                }
            }
        }

        // Record the id -> key mapping once the content borrow is
        // released, so the fallback above can find this slot if a later
        // delta carries the same id under a different wire index.
        if let Some(id) = id_to_register {
            self.tool_calls_by_id.insert(id, key);
        }

        // Order on the wire: Start before Delta. Both pushes need a
        // clone of `self.partial` so we do them once the mutable borrow
        // above is released.
        if emit_start {
            events.push(AssistantMessageEvent::ToolCallStart {
                content_index,
                partial: self.partial.clone(),
            });
        }
        if let Some(arg_str) = delta_arg_str {
            events.push(AssistantMessageEvent::ToolCallDelta {
                content_index,
                delta: arg_str,
                partial: self.partial.clone(),
            });
        }
    }

    fn close_text(&mut self, events: &mut Vec<AssistantMessageEvent>) {
        if let Some(idx) = self.text_index.take() {
            let content = match self.partial.content.get(idx) {
                Some(AssistantContent::Text(t)) => t.text.clone(),
                _ => String::new(),
            };
            events.push(AssistantMessageEvent::TextEnd {
                content_index: idx,
                content,
                partial: self.partial.clone(),
            });
        }
    }

    fn close_thinking(&mut self, events: &mut Vec<AssistantMessageEvent>) {
        if let Some(idx) = self.thinking_index.take() {
            let content = match self.partial.content.get(idx) {
                Some(AssistantContent::Thinking(t)) => t.thinking.clone(),
                _ => String::new(),
            };
            events.push(AssistantMessageEvent::ThinkingEnd {
                content_index: idx,
                content,
                partial: self.partial.clone(),
            });
        }
    }

    /// Close any in-flight content blocks. Called when the wire
    /// signals end-of-message via `finish_reason`. Tool-call End
    /// events pull their canonical `arguments` value from a strict
    /// reparse (falling back to the streaming partial parser if the
    /// model produced malformed JSON, in which case we synthesize an
    /// empty object).
    fn close_open_blocks(&mut self, events: &mut Vec<AssistantMessageEvent>) {
        self.close_text(events);
        self.close_thinking(events);

        // Emit ToolCallEnd events in source order. The wire sends
        // tool calls with stable indices, so we sort by `wire_index`
        // to keep ordering deterministic.
        let mut entries: Vec<(i32, ToolCallSlot)> = self.tool_calls.drain().collect();
        entries.sort_by_key(|(idx, _)| *idx);
        for (_, slot) in entries {
            let content_index = slot.content_index;
            // Final, definitive parse: the partial parser already tries
            // strict JSON first and escalates through repair / completion
            // before falling back to an empty object.
            let parsed: Value = parse_streaming_json(&slot.arguments);
            let mut tool_call_snapshot = None;
            if let Some(AssistantContent::ToolCall(tc)) =
                self.partial.content.get_mut(content_index)
            {
                tc.arguments = parsed.clone();
                tool_call_snapshot = Some(tc.clone());
            }
            if let Some(tool_call) = tool_call_snapshot {
                events.push(AssistantMessageEvent::ToolCallEnd {
                    content_index,
                    tool_call,
                    partial: self.partial.clone(),
                });
            }
        }
    }

    /// Whether the wire stream delivered its terminal signal. For Chat
    /// Completions that is a non-null `finish_reason` on some choice; the
    /// stream closes after it (a trailing usage-only chunk may follow).
    /// When `false` at stream end the response was truncated mid-flight.
    fn saw_terminal(&self) -> bool {
        self.finish_reason.is_some()
    }

    /// Whether every meaningful protocol fact has arrived. Chat asks for
    /// trailing usage, so a finish reason alone is terminal but not yet ready
    /// to stop polling while the transport remains healthy.
    fn ready_after_trailing_usage(&self) -> bool {
        self.finish_reason.is_some() && self.usage.is_some()
    }

    /// Complete the running partial's usage: fold in whatever the wire
    /// reported, total the tokens and price them at the rates
    /// snapshotted for this call.
    ///
    /// Chat completions reports usage in a chunk of its own rather than
    /// in the opening frame, so this adapter holds it aside in
    /// `self.usage` until a terminal event is built. An exit taken
    /// before that chunk arrives therefore prices a zero usage, and one
    /// taken after prices what arrived: every exit hands out a message
    /// whose `total_tokens` equals its four counts.
    ///
    /// Idempotent: `apply_usage` and `finalize_usage` both assign
    /// rather than accumulate.
    fn seal(&mut self) {
        if let Some(usage) = self.usage.as_ref() {
            apply_usage(&mut self.partial.usage, usage);
        }
        let multiplier = responses_cost_multiplier(
            &self.partial.model,
            self.server_tier.as_ref(),
            self.requested_tier.as_ref(),
        );
        let (cost, multiplier) = tier_pricing(
            &self.cost,
            &self.speed_modes,
            self.server_tier.as_ref().or(self.requested_tier.as_ref()),
            multiplier,
        );
        finalize_usage(&mut self.partial.usage, cost, multiplier);
    }

    /// The terminal event for a stream the client cancelled mid-flight.
    ///
    /// Named rather than written inline at the cancel arm so the seal
    /// cannot be dropped from it without a test noticing.
    fn cancelled(&mut self) -> AssistantMessageEvent {
        self.seal();
        AssistantMessageEvent::aborted(self.partial.clone())
    }

    /// Terminalize an SDK item failure from the state that consumed every
    /// preceding frame. A protocol finish wins over later transport noise.
    fn client_failed(mut self, error: AssistantError) -> AssistantMessageEvent {
        if self.saw_terminal() {
            return self.finalize();
        }
        self.seal();
        self.partial.stop_reason = StopReason::Error;
        self.partial.error = Some(error);
        AssistantMessageEvent::Error {
            reason: ErrorReason::Error,
            error: self.partial,
        }
    }

    /// Build the stream's terminal event, classifying a stream that ended
    /// before its `finish_reason` as a retryable truncation error rather
    /// than a successful `Done`.
    /// Otherwise defers to [`Self::finalize`].
    fn finalize_or_truncate(mut self) -> AssistantMessageEvent {
        if self.saw_terminal() {
            self.finalize()
        } else {
            tracing::debug!(
                api = %self.partial.api,
                "stream ended before terminal frame; treating response as truncated (retryable)"
            );
            // OpenAI sends usage after `finish_reason`, so this is a no-op
            // for its truncations. Keep the harvest defensive for compatible
            // endpoints that disclose usage earlier.
            self.seal();
            AssistantMessageEvent::truncated(self.partial.clone())
        }
    }

    /// Build the terminal event that wraps up the stream.
    fn finalize(mut self) -> AssistantMessageEvent {
        // Defensive: if the upstream stream closed without surfacing
        // a finish_reason for every choice, close any blocks we
        // still have open here.
        let mut tail = Vec::new();
        self.close_open_blocks(&mut tail);
        // On the normal terminal path the close-block events were
        // already emitted in `process` when the `finish_reason` chunk
        // arrived. We only reach `finalize` after `saw_terminal`, so
        // this is a defensive no-op and `tail` is empty. Drop whatever
        // it produces: the terminal snapshot in `partial.content`
        // already carries the complete, closed content.
        let _ = tail;

        self.seal();

        let (stop_reason, done_reason, error_detail) = classify_finish(&self.finish_reason);

        self.partial.stop_reason = stop_reason.clone();

        if let Some(reason) = done_reason {
            return AssistantMessageEvent::Done {
                reason,
                message: self.partial,
            };
        }

        if self.partial.error.is_none() {
            self.partial.error = Some(error_detail.unwrap_or_else(|| {
                AssistantError::new(
                    ErrorCategory::Unknown,
                    format!(
                        "openai-completions: terminated without recognized finish_reason ({:?})",
                        self.finish_reason
                    ),
                )
            }));
        }
        AssistantMessageEvent::Error {
            reason: ErrorReason::Error,
            error: self.partial,
        }
    }
}

/// Map a `finish_reason` to the unified terminal triple.
///
/// Returns `(stop_reason, done_reason, error_detail)`. When
/// `done_reason` is `Some`, the message terminates with `Done`;
/// otherwise it terminates with `Error` and `error_detail` is set.
fn classify_finish(
    finish: &Option<FinishReason>,
) -> (StopReason, Option<DoneReason>, Option<AssistantError>) {
    match finish {
        Some(FinishReason::Stop) => (StopReason::Stop, Some(DoneReason::Stop), None),
        Some(FinishReason::Length) => (StopReason::Length, Some(DoneReason::Length), None),
        Some(FinishReason::ToolCalls) | Some(FinishReason::FunctionCall) => {
            (StopReason::ToolUse, Some(DoneReason::ToolUse), None)
        }
        Some(FinishReason::ContentFilter) => (
            StopReason::Error,
            None,
            Some(classify_openai_finish_reason(
                "content_filter",
                "Provider finish_reason: content_filter".to_string(),
            )),
        ),
        Some(FinishReason::NetworkError) => (
            StopReason::Error,
            None,
            Some(classify_openai_finish_reason(
                "network_error",
                "Provider finish_reason: network_error".to_string(),
            )),
        ),
        Some(FinishReason::Other(other)) => (
            StopReason::Error,
            None,
            Some(classify_openai_finish_reason(
                other,
                format!("Provider finish_reason: {other}"),
            )),
        ),
        None => (StopReason::Stop, Some(DoneReason::Stop), None),
    }
}

// ---------------------------------------------------------------------------
// Usage merging + cost
// ---------------------------------------------------------------------------

fn apply_usage(target: &mut Usage, source: &ChatUsage) {
    let cached = source
        .prompt_tokens_details
        .as_ref()
        .and_then(|d| d.cached_tokens)
        .map(u64::from)
        .unwrap_or(0);
    let cache_write = source
        .prompt_tokens_details
        .as_ref()
        .and_then(|d| d.cache_write_tokens)
        .map(u64::from)
        .unwrap_or(0);

    // when an OpenAI-compatible provider reports cache_write
    // tokens *inside* the cached_tokens count, subtract them so the
    // result is a pure cache-read figure.
    let cache_read = if cache_write > 0 {
        cached.saturating_sub(cache_write)
    } else {
        cached
    };

    let prompt_tokens = u64::from(source.prompt_tokens);
    let input = prompt_tokens
        .saturating_sub(cache_read)
        .saturating_sub(cache_write);

    target.input = input;
    target.cache_read = cache_read;
    target.cache_write = cache_write;
    // completion_tokens already includes reasoning tokens as a
    // subset on native OpenAI; do not add reasoning_tokens separately.
    target.output = u64::from(source.completion_tokens);
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::InputModality;
    use crate::types::{
        ApiKeyResolver, AssistantContent, Message, OnPayload, ThinkingContent, UserContent,
        UserMessage,
    };
    use openai_sdk::types::chat_completions::{
        ChatCompletionStreamChoice, ChatCompletionStreamResponseDelta, FunctionCallDelta,
        PromptTokensDetails, Role, ToolCallDelta,
    };
    use tokio_util::sync::CancellationToken;

    fn fake_model() -> ModelInfo {
        ModelInfo {
            custom_auth: None,
            provider_name: None,
            supports_tools: true,
            output: vec![crate::registry::InputModality::Text],
            id: "gpt-5".into(),
            name: "GPT-5".into(),
            family: None,
            api: API_NAME.into(),
            provider: "openai".into(),
            base_url: "https://api.openai.com/v1".into(),
            reasoning: true,
            reasoning_options: Vec::new(),
            inherit_parent_context: false,
            supports_verbosity: false,
            default_verbosity: None,
            speed_modes: Vec::new(),
            default_speed: None,
            input: vec![InputModality::Text],
            cost: ModelCost {
                input: 1.25,
                output: 10.0,
                cache_read: 0.125,
                cache_write: 0.0,
                tiers: Vec::new(),
            },
            context_window: 200_000,
            max_tokens: 16_000,
        }
    }

    #[tokio::test]
    async fn live_speed_requests_and_accounting_share_the_effective_tier() {
        for (served, rates, expected, observed) in [
            (Some("priority"), true, 38.0, Some("fast")),
            (Some("fast"), true, 38.0, Some("fast")),
            (None, true, 38.0, None),
            (Some("default"), true, 11.25, Some("standard")),
            (Some("future-tier"), true, 11.25, Some("future-tier")),
            (Some("priority"), false, 11.25, Some("fast")),
            (Some("ultrafast"), true, 11.25, Some("ultrafast")),
            (Some("flex"), true, 11.25, Some("flex")),
            (Some("scale"), true, 11.25, Some("scale")),
            (Some("auto"), true, 11.25, None),
            (Some(""), true, 11.25, None),
        ] {
            let mut chunk = empty_chunk();
            chunk.service_tier = served.map(|tier| OpenAIServiceTier::from(tier.to_owned()));
            chunk.usage = Some(ChatUsage {
                prompt_tokens: 1_000_000,
                completion_tokens: 1_000_000,
                total_tokens: 2_000_000,
                prompt_tokens_details: None,
                completion_tokens_details: None,
            });
            let finish = finish_chunk(FinishReason::Stop);
            let events = vec![
                serde_json::to_string(&finish).unwrap(),
                serde_json::to_string(&chunk).unwrap(),
            ];
            let server =
                crate::provider_test_support::held_sse_server("POST /v1/chat/completions", events)
                    .await;
            let mut model = fake_model();
            model.base_url = format!("{}/v1", server.base_url);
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
                OpenAiCompletionsProvider::default()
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
            assert_eq!(result.stop_reason, StopReason::Stop);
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
        let mut model = fake_model();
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
                Some(OpenAIServiceTier::Default)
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
            Some(OpenAIServiceTier::Default)
        );
        model.provider = "compatible".into();
        model.base_url = "https://compatible.example/v1".into();
        for speed in [
            None,
            Some(crate::types::Speed::Standard),
            Some(crate::types::Speed::Fast),
        ] {
            let options = StreamOptions {
                speed,
                ..Default::default()
            };
            assert!(
                build_request(&model, &Context::new("sys"), &options, &ThinkingLevel::Off)
                    .service_tier
                    .is_none(),
                "tierless compatible endpoints must not receive unsupported parameters"
            );
        }
    }

    #[tokio::test]
    async fn raw_source_prior_calls_replay_on_json_fallback() {
        crate::provider_test_support::raw_source::verify_json_fallback(
            fake_model(),
            labeled_options(CancellationToken::new()),
        )
        .await;
    }

    fn labeled_options(cancel: CancellationToken) -> StreamOptions {
        let mut options = StreamOptions {
            cancel: Some(cancel),
            ..StreamOptions::default()
        };
        options.set_api_key_resolver(Some(ApiKeyResolver::new(|| async {
            Ok(crate::types::ResolvedApiKey {
                key: "fixture-key".to_string(),
                account: Some("work".to_string()),
            })
        })));
        options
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

    #[test]
    fn a_terminal_message_keeps_the_account_stamped_at_construction() {
        let state = StreamState::new_with_account(&fake_model(), Some("work".to_string()));
        let terminal = state.finalize_or_truncate();
        assert_eq!(terminal.partial().account.as_deref(), Some("work"));
    }

    #[test]
    fn an_exit_without_state_records_only_an_account_that_resolved() {
        assert_eq!(empty_partial(&fake_model(), None).account, None);
        assert_eq!(
            empty_partial(&fake_model(), Some("work"))
                .account
                .as_deref(),
            Some("work")
        );
    }

    fn non_reasoning_model() -> ModelInfo {
        ModelInfo {
            id: "gpt-4o".into(),
            name: "GPT-4o".into(),
            family: None,
            reasoning: false,
            ..fake_model()
        }
    }

    // ----- Conversion helpers -----

    #[test]
    fn build_request_uses_developer_role_for_reasoning_models() {
        let context = Context::new("you are helpful");
        let req = build_request(
            &fake_model(),
            &context,
            &StreamOptions::default(),
            &ThinkingLevel::Off,
        );
        match &req.messages[0] {
            ChatCompletionRequestMessage::Developer { content, .. } => match content {
                ChatCompletionTextContent::String(s) => assert_eq!(s, "you are helpful"),
                _ => panic!("unexpected content shape"),
            },
            other => panic!("expected developer role, got {other:?}"),
        }
    }

    #[test]
    fn build_request_uses_system_role_for_non_reasoning_models() {
        let context = Context::new("you are helpful");
        let req = build_request(
            &non_reasoning_model(),
            &context,
            &StreamOptions::default(),
            &ThinkingLevel::Off,
        );
        match &req.messages[0] {
            ChatCompletionRequestMessage::System { content, .. } => match content {
                ChatCompletionTextContent::String(s) => assert_eq!(s, "you are helpful"),
                _ => panic!("unexpected content shape"),
            },
            other => panic!("expected system role, got {other:?}"),
        }
    }

    #[test]
    fn build_request_omits_reasoning_effort_on_non_reasoning_models() {
        let context = Context::new("sys");
        let req = build_request(
            &non_reasoning_model(),
            &context,
            &StreamOptions::default(),
            &ThinkingLevel::High,
        );
        assert!(req.reasoning_effort.is_none());
    }

    #[test]
    fn build_request_sets_store_false_and_include_usage() {
        let context = Context::new("sys");
        let req = build_request(
            &fake_model(),
            &context,
            &StreamOptions::default(),
            &ThinkingLevel::Off,
        );
        assert_eq!(req.store, Some(false));
        assert_eq!(
            req.stream_options
                .as_ref()
                .and_then(|s| s.include_usage)
                .unwrap_or(false),
            true
        );
    }

    #[test]
    fn reasoning_effort_maps_one_to_one() {
        // Each level passes straight through to the wire enum,
        // one-to-one. `off` maps to the explicit `none` rung.
        assert!(matches!(
            map_reasoning_effort(&ThinkingLevel::Off),
            ReasoningEffort::None
        ));
        assert!(matches!(
            map_reasoning_effort(&ThinkingLevel::XHigh),
            ReasoningEffort::XHigh
        ));
        assert!(matches!(
            map_reasoning_effort(&ThinkingLevel::Minimal),
            ReasoningEffort::Minimal
        ));
        assert!(matches!(
            map_reasoning_effort(&ThinkingLevel::High),
            ReasoningEffort::High
        ));
    }

    #[test]
    fn assistant_with_only_thinking_is_dropped_on_outbound() {
        let assistant = AssistantMessage {
            content: vec![AssistantContent::Thinking(ThinkingContent {
                thinking: "private thoughts".into(),
                thinking_signature: None,
                redacted: false,
            })],
            api: API_NAME.into(),
            provider: "openai".into(),
            model: "gpt-5".into(),
            account: None,
            response_id: None,
            usage: Usage::default(),
            stop_reason: StopReason::Stop,
            error: None,
            timestamp: 0,
        };
        let mut out = Vec::new();
        convert_messages(&[Message::Assistant(assistant)], &mut out);
        assert!(out.is_empty(), "thinking-only assistant should be dropped");
    }

    #[test]
    fn tool_result_with_image_emits_followup_user_message() {
        let mut tr = ToolResultMessage::text("call_1", "screenshot", "captured", false);
        tr.content.push(UserContent::image("aGVsbG8=", "image/png"));
        let mut out = Vec::new();
        convert_messages(&[Message::ToolResult(tr)], &mut out);
        assert_eq!(out.len(), 2);
        assert!(matches!(out[0], ChatCompletionRequestMessage::Tool { .. }));
        match &out[1] {
            ChatCompletionRequestMessage::User { content, .. } => match content {
                ChatCompletionUserContent::Array(parts) => {
                    assert_eq!(parts.len(), 1);
                    assert!(matches!(
                        parts[0],
                        ChatCompletionUserContentPart::ImageUrl { .. }
                    ));
                }
                _ => panic!("expected array content for image followup"),
            },
            _ => panic!("expected user followup, got {:?}", out[1]),
        }
    }

    #[test]
    fn user_image_serializes_as_data_url() {
        let user = UserMessage {
            content: vec![
                UserContent::text("describe this"),
                UserContent::image("Zm9v", "image/png"),
            ],
            timestamp: 0,
        };
        let m = convert_user_message(&user);
        match m {
            ChatCompletionRequestMessage::User {
                content: ChatCompletionUserContent::Array(parts),
                ..
            } => {
                assert_eq!(parts.len(), 2);
                match &parts[1] {
                    ChatCompletionUserContentPart::ImageUrl { image_url } => {
                        assert!(image_url.url.starts_with("data:image/png;base64,"));
                        assert!(image_url.url.ends_with("Zm9v"));
                    }
                    other => panic!("expected ImageUrl, got {other:?}"),
                }
            }
            other => panic!("expected user message with array content, got {other:?}"),
        }
    }

    #[test]
    fn tool_choice_omitted_when_no_tools() {
        // Even an explicit `Required` should be dropped when there are
        // no tools — the API rejects it otherwise.
        assert!(to_chat_tool_choice(Some(&ToolChoice::Required), false).is_none());
        assert!(to_chat_tool_choice(Some(&ToolChoice::Auto), false).is_none());
        let with_tools = to_chat_tool_choice(Some(&ToolChoice::Required), true).unwrap();
        match with_tools {
            ChatToolChoice::String(s) => assert_eq!(s, "required"),
            _ => panic!("expected string tool choice"),
        }
        let named =
            to_chat_tool_choice(Some(&ToolChoice::Tool { name: "ls".into() }), true).unwrap();
        match named {
            ChatToolChoice::Object { r#type, function } => {
                assert_eq!(r#type, "function");
                assert_eq!(function.name, "ls");
            }
            _ => panic!("expected object tool choice"),
        }
    }

    // ----- Streaming state machine -----

    fn empty_chunk() -> CreateChatCompletionStreamResponse {
        #[allow(deprecated)]
        CreateChatCompletionStreamResponse {
            id: "chatcmpl_1".into(),
            object: "chat.completion.chunk".into(),
            created: 0,
            model: "gpt-5".into(),
            choices: Vec::new(),
            usage: None,
            system_fingerprint: None,
            service_tier: None,
        }
    }

    fn delta_chunk(delta: ChatCompletionStreamResponseDelta) -> CreateChatCompletionStreamResponse {
        let mut chunk = empty_chunk();
        chunk.choices.push(ChatCompletionStreamChoice {
            index: 0,
            delta,
            finish_reason: None,
            logprobs: None,
        });
        chunk
    }

    fn finish_chunk(reason: FinishReason) -> CreateChatCompletionStreamResponse {
        let mut chunk = empty_chunk();
        chunk.choices.push(ChatCompletionStreamChoice {
            index: 0,
            delta: ChatCompletionStreamResponseDelta {
                role: None,
                content: None,
                refusal: None,
                reasoning_content: None,
                tool_calls: Vec::new(),
            },
            finish_reason: Some(reason),
            logprobs: None,
        });
        chunk
    }

    #[test]
    fn records_requested_model_id_not_wire_model() {
        // The wire echoes a dated snapshot id; the produced message must
        // record the requested catalog id so a same-session continuation
        // stays same-model and session resume matches the catalog. Only the
        // first chunk's id matters here; the terminal chunk's matching id is
        // incidental.
        let mut first = empty_chunk();
        first.model = "gpt-5-2026-04-23".into();
        let msg = replay_sse_events(&fake_model(), [first, finish_chunk(FinishReason::Stop)]);
        assert_eq!(msg.model, "gpt-5");
    }

    fn text_delta(text: &str) -> ChatCompletionStreamResponseDelta {
        ChatCompletionStreamResponseDelta {
            role: None,
            content: Some(text.into()),
            refusal: None,
            reasoning_content: None,
            tool_calls: Vec::new(),
        }
    }

    fn thinking_delta(text: &str) -> ChatCompletionStreamResponseDelta {
        ChatCompletionStreamResponseDelta {
            role: None,
            content: None,
            refusal: None,
            reasoning_content: Some(text.into()),
            tool_calls: Vec::new(),
        }
    }

    fn tool_call_delta(
        index: i32,
        id: Option<&str>,
        name: Option<&str>,
        args: Option<&str>,
    ) -> ChatCompletionStreamResponseDelta {
        ChatCompletionStreamResponseDelta {
            role: None,
            content: None,
            refusal: None,
            reasoning_content: None,
            tool_calls: vec![ToolCallDelta {
                index,
                id: id.map(|s| s.to_string()),
                r#type: None,
                function: Some(FunctionCallDelta {
                    name: name.map(|s| s.to_string()),
                    arguments: args.map(|s| s.to_string()),
                }),
                custom: None,
            }],
        }
    }

    #[test]
    fn streamstate_text_pipeline() {
        let mut state = StreamState::new(&fake_model());
        let mut events = Vec::new();
        events.extend(state.process(delta_chunk(text_delta("he"))));
        events.extend(state.process(delta_chunk(text_delta("llo"))));
        events.extend(state.process(finish_chunk(FinishReason::Stop)));

        assert!(matches!(events[0], AssistantMessageEvent::Start { .. }));
        assert!(matches!(events[1], AssistantMessageEvent::TextStart { .. }));
        match &events[2] {
            AssistantMessageEvent::TextDelta { delta, .. } => assert_eq!(delta, "he"),
            other => panic!("expected TextDelta, got {other:?}"),
        }
        // Second chunk only emits the second TextDelta (no second Start).
        match &events[3] {
            AssistantMessageEvent::TextDelta { delta, .. } => assert_eq!(delta, "llo"),
            other => panic!("expected TextDelta, got {other:?}"),
        }
        // finish_reason closes the text block.
        match events.last().unwrap() {
            AssistantMessageEvent::TextEnd { content, .. } => assert_eq!(content, "hello"),
            other => panic!("expected TextEnd, got {other:?}"),
        }

        let final_event = state.finalize();
        match final_event {
            AssistantMessageEvent::Done { reason, message } => {
                assert_eq!(reason, DoneReason::Stop);
                assert_eq!(message.content.len(), 1);
            }
            other => panic!("expected Done, got {other:?}"),
        }
    }

    #[test]
    fn streamstate_thinking_then_text() {
        let mut state = StreamState::new(&fake_model());
        let mut events = Vec::new();
        events.extend(state.process(delta_chunk(thinking_delta("hmm"))));
        events.extend(state.process(delta_chunk(text_delta("answer"))));
        events.extend(state.process(finish_chunk(FinishReason::Stop)));

        // Order: Start, ThinkingStart, ThinkingDelta, ThinkingEnd,
        // TextStart, TextDelta, TextEnd.
        let kinds: Vec<&str> = events
            .iter()
            .map(|ev| match ev {
                AssistantMessageEvent::Start { .. } => "Start",
                AssistantMessageEvent::ThinkingStart { .. } => "ThinkingStart",
                AssistantMessageEvent::ThinkingDelta { .. } => "ThinkingDelta",
                AssistantMessageEvent::ThinkingEnd { .. } => "ThinkingEnd",
                AssistantMessageEvent::TextStart { .. } => "TextStart",
                AssistantMessageEvent::TextDelta { .. } => "TextDelta",
                AssistantMessageEvent::TextEnd { .. } => "TextEnd",
                _ => "Other",
            })
            .collect();
        assert_eq!(
            kinds,
            vec![
                "Start",
                "ThinkingStart",
                "ThinkingDelta",
                "ThinkingEnd",
                "TextStart",
                "TextDelta",
                "TextEnd",
            ]
        );
    }

    #[test]
    fn streamstate_tool_call_partial_arguments() {
        let mut state = StreamState::new(&fake_model());
        let mut events = Vec::new();
        // First delta: id + name + initial arguments.
        events.extend(state.process(delta_chunk(tool_call_delta(
            0,
            Some("call_abc"),
            Some("read_file"),
            Some("{\"path\": "),
        ))));
        // Second delta: more arguments.
        events.extend(state.process(delta_chunk(tool_call_delta(
            0,
            None,
            None,
            Some("\"/tmp/x\"}"),
        ))));
        // Final: finish_reason closes the call.
        events.extend(state.process(finish_chunk(FinishReason::ToolCalls)));

        assert!(matches!(events[0], AssistantMessageEvent::Start { .. }));
        assert!(matches!(
            events
                .iter()
                .find(|e| matches!(e, AssistantMessageEvent::ToolCallStart { .. })),
            Some(_)
        ));
        let end_event = events
            .iter()
            .find(|e| matches!(e, AssistantMessageEvent::ToolCallEnd { .. }))
            .expect("ToolCallEnd present");
        match end_event {
            AssistantMessageEvent::ToolCallEnd { tool_call, .. } => {
                assert_eq!(tool_call.id, "call_abc");
                assert_eq!(tool_call.name, "read_file");
                assert_eq!(tool_call.arguments["path"], "/tmp/x");
            }
            _ => unreachable!(),
        }

        let final_event = state.finalize();
        match final_event {
            AssistantMessageEvent::Done { reason, .. } => {
                assert_eq!(reason, DoneReason::ToolUse);
            }
            other => panic!("expected Done(ToolUse), got {other:?}"),
        }
    }

    #[test]
    fn streamstate_tool_call_id_fallback_when_index_shifts() {
        // Belt-and-suspenders for non-conforming backends: the same
        // tool call's arguments arrive split across two deltas whose
        // wire index changes (0 then 7). With the `id` constant, the
        // second delta must land in the first slot via the id fallback
        // rather than opening a second tool call.
        let mut state = StreamState::new(&fake_model());
        let _ = state.process(delta_chunk(tool_call_delta(
            0,
            Some("call_abc"),
            Some("read_file"),
            Some("{\"path\": "),
        )));
        let _ = state.process(delta_chunk(tool_call_delta(
            7,
            Some("call_abc"),
            None,
            Some("\"/tmp/x\"}"),
        )));
        let _ = state.process(finish_chunk(FinishReason::ToolCalls));

        let final_event = state.finalize();
        let message = match final_event {
            AssistantMessageEvent::Done { message, .. } => message,
            other => panic!("expected Done, got {other:?}"),
        };
        let tool_calls: Vec<_> = message
            .content
            .iter()
            .filter_map(|b| match b {
                AssistantContent::ToolCall(tc) => Some(tc),
                _ => None,
            })
            .collect();
        assert_eq!(tool_calls.len(), 1, "shifted index must not split the call");
        assert_eq!(tool_calls[0].id, "call_abc");
        assert_eq!(tool_calls[0].arguments["path"], "/tmp/x");
    }

    #[test]
    fn streamstate_finalize_classifies_finish_reasons() {
        for (finish, expect_done) in [
            (FinishReason::Stop, Some(DoneReason::Stop)),
            (FinishReason::Length, Some(DoneReason::Length)),
            (FinishReason::ToolCalls, Some(DoneReason::ToolUse)),
            (FinishReason::FunctionCall, Some(DoneReason::ToolUse)),
        ] {
            let (_, done, _) = classify_finish(&Some(finish.clone()));
            assert_eq!(done, expect_done, "for {finish:?}");
        }

        let (stop, done, err) = classify_finish(&Some(FinishReason::ContentFilter));
        assert_eq!(stop, StopReason::Error);
        assert!(done.is_none());
        let err = err.expect("error detail set");
        assert_eq!(err.category, ErrorCategory::ContentFilter);
        assert!(err.message.contains("content_filter"));

        let (stop, done, err) = classify_finish(&Some(FinishReason::NetworkError));
        assert_eq!(stop, StopReason::Error);
        assert!(done.is_none());
        let err = err.expect("error detail set");
        assert_eq!(err.category, ErrorCategory::Transient);
        assert!(err.message.contains("network_error"));

        let (stop, done, err) = classify_finish(&Some(FinishReason::Other("boom".into())));
        assert_eq!(stop, StopReason::Error);
        assert!(done.is_none());
        let err = err.expect("error detail set");
        assert_eq!(err.category, ErrorCategory::Unknown);
        assert!(err.message.contains("boom"));
    }

    #[test]
    fn finalize_or_truncate_classifies_missing_finish_reason_as_transient() {
        // A stream that delivered content but no `finish_reason` chunk
        // (byte stream dropped) must finalize as a retryable transient
        // error, preserving the partial text.
        let mut state = StreamState::new(&fake_model());
        let _ = state.process(delta_chunk(text_delta("partial")));
        assert!(!state.saw_terminal());
        let truncated = state.finalize_or_truncate();
        match truncated {
            AssistantMessageEvent::Error { error, .. } => {
                assert_eq!(error.stop_reason, StopReason::Error);
                assert_eq!(
                    error.error.as_ref().map(|e| e.category),
                    Some(ErrorCategory::Transient),
                );
                match error.content.first() {
                    Some(AssistantContent::Text(t)) => assert_eq!(t.text, "partial"),
                    other => panic!("expected preserved partial text, got {other:?}"),
                }
            }
            other => panic!("expected truncated Error, got {other:?}"),
        }

        // Positive control: a `finish_reason` chunk finalizes as `Done`.
        let mut state = StreamState::new(&fake_model());
        let _ = state.process(delta_chunk(text_delta("partial")));
        let _ = state.process(finish_chunk(FinishReason::Stop));
        assert!(state.saw_terminal());
        let terminal = state.finalize_or_truncate();
        assert!(matches!(terminal, AssistantMessageEvent::Done { .. }));
    }

    #[test]
    fn a_cancelled_stream_harvests_and_prices_the_usage_it_saw() {
        let mut state = StreamState::new(&fake_model());
        let _ = state.process(delta_chunk(text_delta("complete")));
        let _ = state.process(finish_chunk(FinishReason::Stop));
        let _ = state.process(usage_chunk());
        assert!(
            state.saw_terminal(),
            "the fixture must process finish before trailing usage"
        );
        assert_eq!(
            state.partial.usage.total_tokens, 0,
            "the cancel must find usage still unharvested in the side field"
        );

        match state.cancelled() {
            AssistantMessageEvent::Error { error, .. } => {
                assert_eq!(error.usage.total_tokens, 120);
                let expected = 0.000_075 + 0.000_2 + 0.000_003_125;
                assert!(
                    (error.usage.cost.total - expected).abs() < 1e-12,
                    "a cancelled turn is priced from the harvested usage: got {} expected {expected}",
                    error.usage.cost.total
                );
            }
            other => panic!("expected an aborted Error event, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn the_live_mid_stream_cancel_emits_the_states_aborted_terminal() {
        let mut opening = text_delta("partial");
        opening.role = Some(Role::Assistant);
        let mut chunk = delta_chunk(opening);
        chunk.service_tier = Some(OpenAIServiceTier::Priority);
        let event = serde_json::to_string(&chunk).expect("serialize opening chunk");
        let server =
            crate::provider_test_support::held_sse_server("POST /v1/chat/completions", vec![event])
                .await;
        let mut model = fake_model();
        model.base_url = format!("{}/v1", server.base_url);
        let token = CancellationToken::new();
        let options = labeled_options(token.clone());
        let mut stream =
            OpenAiCompletionsProvider::default().stream(&model, &Context::new("system"), &options);

        let delta = tokio::time::timeout(std::time::Duration::from_secs(5), async {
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
        .expect("provider emits the opening text");
        assert_eq!(delta, "partial");
        token.cancel();
        let terminal = tokio::time::timeout(std::time::Duration::from_secs(5), stream.result())
            .await
            .expect("cancel emits terminal");
        server.finish().await;

        assert_eq!(terminal.stop_reason, StopReason::Aborted);
        assert_eq!(terminal.account.as_deref(), Some("work"));
        assert_eq!(terminal.usage.served_speed.as_deref(), Some("fast"));
        match terminal.content.first() {
            Some(AssistantContent::Text(text)) => assert_eq!(text.text, "partial"),
            other => panic!("expected preserved partial text, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_handshake_cancel_keeps_the_account_that_resolved() {
        let mut server =
            crate::provider_test_support::held_handshake_server("POST /v1/chat/completions").await;
        let mut model = fake_model();
        model.base_url = format!("{}/v1", server.base_url);
        let token = CancellationToken::new();
        let options = labeled_options(token.clone());
        let stream =
            OpenAiCompletionsProvider::default().stream(&model, &Context::new("system"), &options);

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
    async fn cancellation_from_the_payload_callback_issues_nothing() {
        let server =
            crate::provider_test_support::openai_error_server("POST /v1/chat/completions").await;
        let mut model = fake_model();
        model.base_url = format!("{}/v1", server.base_url);
        let token = CancellationToken::new();
        let mut options = labeled_options(token.clone());
        options.on_payload = Some(OnPayload::new(move |_| token.cancel()));
        let stream =
            OpenAiCompletionsProvider::default().stream(&model, &Context::new("system"), &options);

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
            crate::provider_test_support::openai_error_server("POST /v1/chat/completions").await;
        let mut model = fake_model();
        model.base_url = format!("{}/v1", server.base_url);
        let options = labeled_options(CancellationToken::new());
        let stream =
            OpenAiCompletionsProvider::default().stream(&model, &Context::new("system"), &options);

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
    async fn a_live_sdk_read_failure_keeps_chat_state() {
        let mut opening = text_delta("partial");
        opening.role = Some(Role::Assistant);
        let mut chunk = delta_chunk(opening);
        chunk.service_tier = Some(OpenAIServiceTier::Priority);
        let event = serde_json::to_string(&chunk).expect("serialize opening chunk");
        let server = crate::provider_test_support::failing_sse_server(
            "POST /v1/chat/completions",
            vec![event],
        )
        .await;
        let mut model = fake_model();
        model.base_url = format!("{}/v1", server.base_url);
        let options = labeled_options(CancellationToken::new());
        let mut stream =
            OpenAiCompletionsProvider::default().stream(&model, &Context::new("system"), &options);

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
        .expect("provider emits the opening text");
        assert_eq!(observed, "partial");
        server.finish().await;
        let terminal = tokio::time::timeout(std::time::Duration::from_secs(5), stream.result())
            .await
            .expect("body failure emits terminal");

        assert_eq!(terminal.stop_reason, StopReason::Error);
        assert_eq!(terminal.response_id.as_deref(), Some("chatcmpl_1"));
        assert_eq!(terminal.account.as_deref(), Some("work"));
        assert_eq!(terminal.usage.served_speed.as_deref(), Some("fast"));
        assert_eq!(message_text(&terminal), "partial");
        assert_eq!(terminal.usage.total_tokens, 0);
        let error = terminal.error.expect("transport error retained");
        assert_eq!(error.category, ErrorCategory::Transient);
        assert!(
            error.message.contains("internal:"),
            "got: {}",
            error.message
        );
    }

    #[tokio::test]
    async fn chat_finish_reason_precedes_a_later_body_failure() {
        let events = vec![
            serde_json::to_string(&delta_chunk(text_delta("complete"))).expect("serialize text"),
            serde_json::to_string(&finish_chunk(FinishReason::Stop)).expect("serialize finish"),
        ];
        let server =
            crate::provider_test_support::failing_sse_server("POST /v1/chat/completions", events)
                .await;
        let mut model = fake_model();
        model.base_url = format!("{}/v1", server.base_url);
        let options = labeled_options(CancellationToken::new());
        let mut stream =
            OpenAiCompletionsProvider::default().stream(&model, &Context::new("system"), &options);

        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                match stream.next().await {
                    Some(AssistantMessageEvent::TextEnd { .. }) => break,
                    Some(event) if event.is_terminal() => {
                        panic!("provider terminated before observing finish: {event:?}")
                    }
                    Some(_) => {}
                    None => panic!("provider stream ended before observing finish"),
                }
            }
        })
        .await
        .expect("provider observes finish_reason");
        server.finish().await;
        let terminal = tokio::time::timeout(std::time::Duration::from_secs(5), stream.result())
            .await
            .expect("finished response terminalizes after body failure");

        assert_eq!(terminal.stop_reason, StopReason::Stop);
        assert!(terminal.error.is_none());
        assert_eq!(message_text(&terminal), "complete");
        assert_eq!(terminal.usage.total_tokens, 0);
    }

    #[tokio::test]
    async fn chat_stops_after_first_finish_and_trailing_usage() {
        let events = vec![
            serde_json::to_string(&delta_chunk(text_delta("A"))).expect("serialize text A"),
            serde_json::to_string(&finish_chunk(FinishReason::Stop)).expect("serialize stop"),
            serde_json::to_string(&delta_chunk(text_delta("B"))).expect("serialize text B"),
            serde_json::to_string(&finish_chunk(FinishReason::NetworkError))
                .expect("serialize conflicting finish"),
            serde_json::to_string(&usage_chunk()).expect("serialize usage"),
        ];
        let server =
            crate::provider_test_support::held_sse_server("POST /v1/chat/completions", events)
                .await;
        let mut model = fake_model();
        model.base_url = format!("{}/v1", server.base_url);
        let options = labeled_options(CancellationToken::new());
        let stream =
            OpenAiCompletionsProvider::default().stream(&model, &Context::new("system"), &options);

        let terminal = tokio::time::timeout(std::time::Duration::from_secs(5), stream.result())
            .await
            .expect("finish plus usage returns before HTTP body closes");
        server.finish().await;

        assert_eq!(terminal.stop_reason, StopReason::Stop);
        assert!(terminal.error.is_none());
        assert_eq!(message_text(&terminal), "A");
        assert_eq!(terminal.usage.total_tokens, 120);
        let expected = 0.000_075 + 0.000_2 + 0.000_003_125;
        assert!((terminal.usage.cost.total - expected).abs() < 1e-12);
    }

    #[tokio::test]
    async fn chat_retryable_finish_keeps_trailing_usage() {
        let mut usage = usage_chunk();
        usage.service_tier = Some(OpenAIServiceTier::Priority);
        let events = vec![
            serde_json::to_string(&delta_chunk(text_delta("partial"))).expect("serialize text"),
            serde_json::to_string(&finish_chunk(FinishReason::NetworkError))
                .expect("serialize finish"),
            serde_json::to_string(&usage).expect("serialize usage"),
        ];
        let server =
            crate::provider_test_support::held_sse_server("POST /v1/chat/completions", events)
                .await;
        let mut model = fake_model();
        model.base_url = format!("{}/v1", server.base_url);
        let options = labeled_options(CancellationToken::new());
        let stream =
            OpenAiCompletionsProvider::default().stream(&model, &Context::new("system"), &options);

        let terminal = tokio::time::timeout(std::time::Duration::from_secs(5), stream.result())
            .await
            .expect("retryable finish plus usage returns before body closes");
        server.finish().await;

        assert_eq!(terminal.stop_reason, StopReason::Error);
        assert_eq!(terminal.usage.served_speed.as_deref(), Some("fast"));
        assert_eq!(message_text(&terminal), "partial");
        assert_eq!(terminal.usage.total_tokens, 120);
        assert_eq!(
            terminal.error.as_ref().map(|error| error.category),
            Some(ErrorCategory::Transient)
        );
    }

    /// The trailing usage-only chunk: prompt 100 of which 40 cached and
    /// 15 of those a cache write, completion 20.
    fn usage_chunk() -> CreateChatCompletionStreamResponse {
        let mut chunk = empty_chunk();
        chunk.usage = Some(ChatUsage {
            prompt_tokens: 100,
            completion_tokens: 20,
            total_tokens: 120,
            prompt_tokens_details: Some(PromptTokensDetails {
                audio_tokens: None,
                cached_tokens: Some(40),
                cache_write_tokens: Some(15),
            }),
            completion_tokens_details: None,
        });
        chunk
    }

    #[test]
    fn streamstate_usage_subtracts_cache_write_from_cached() {
        let mut state = StreamState::new(&fake_model());
        let _ = state.process(delta_chunk(text_delta("hi")));
        let _ = state.process(finish_chunk(FinishReason::Stop));
        // Streaming usage on the final chunk.
        let mut chunk = empty_chunk();
        chunk.usage = Some(ChatUsage {
            prompt_tokens: 100,
            completion_tokens: 20,
            total_tokens: 120,
            prompt_tokens_details: Some(PromptTokensDetails {
                audio_tokens: None,
                cached_tokens: Some(40),
                cache_write_tokens: Some(15),
            }),
            completion_tokens_details: None,
        });
        let _ = state.process(chunk);

        let event = state.finalize();
        match event {
            AssistantMessageEvent::Done { message, .. } => {
                assert_eq!(message.usage.cache_write, 15);
                assert_eq!(message.usage.cache_read, 25); // 40 - 15
                assert_eq!(message.usage.input, 60); // 100 - 25 - 15
                assert_eq!(message.usage.output, 20);
                assert_eq!(message.usage.total_tokens, 120);
            }
            other => panic!("expected Done, got {other:?}"),
        }
    }

    #[test]
    fn streamstate_usage_pure_cache_read_when_no_cache_write() {
        let mut state = StreamState::new(&fake_model());
        let _ = state.process(delta_chunk(text_delta("hi")));
        let _ = state.process(finish_chunk(FinishReason::Stop));
        let mut chunk = empty_chunk();
        chunk.usage = Some(ChatUsage {
            prompt_tokens: 50,
            completion_tokens: 10,
            total_tokens: 60,
            prompt_tokens_details: Some(PromptTokensDetails {
                audio_tokens: None,
                cached_tokens: Some(30),
                cache_write_tokens: None,
            }),
            completion_tokens_details: None,
        });
        let _ = state.process(chunk);

        match state.finalize() {
            AssistantMessageEvent::Done { message, .. } => {
                assert_eq!(message.usage.cache_read, 30);
                assert_eq!(message.usage.cache_write, 0);
                assert_eq!(message.usage.input, 20);
            }
            other => panic!("expected Done, got {other:?}"),
        }
    }
}
