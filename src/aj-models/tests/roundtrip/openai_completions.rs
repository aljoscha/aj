//! OpenAI Chat Completions round-trip tests.
//!
//! For each scenario covering an `AssistantContent` variant the provider
//! emits, runs the test shapes:
//!
//! - **Parse**: fixture SSE → unified `AssistantMessage`. Asserts the
//!   structural fields the round-trip requires preserving (text, tool-call
//!   ids/names/arguments, reasoning capture from compatible providers)
//!   against the canonical, hand-built message.
//! - **Serialize**: hand-built `AssistantMessage` → request item JSON.
//!   Compares against the golden `<scenario>.request.json` file. The
//!   comparison is performed on `serde_json::Value`s, not byte streams,
//!   so field ordering and whitespace don't break the assertion.
//! - **Semantic round-trip**: parsed `AssistantMessage` → request item
//!   → re-parsed back to `AssistantMessage`. Asserts the content blocks
//!   round-trip field-equal modulo metadata that the invariant
//!   explicitly does not require preserving.
//!
//! For `openai-completions`, reasoning is explicitly listed under the
//! deliberately-not-preserved set (the public API does not accept
//! `reasoning_content` on input). The `reasoning_text`
//! scenario asserts that drop behavior directly: the parsed message has
//! a `Thinking` block, the request item drops it, and the reparsed
//! message contains only the text.

use openai_sdk::types::chat_completions::{
    ChatCompletionRequestMessage, CreateChatCompletionStreamResponse,
};
use serde_json::Value;

use aj_models::openai::provider::{
    assistant_message_to_request_item, parse_assistant_request_item, replay_sse_events,
};
use aj_models::registry::{InputModality, ModelCost, ModelInfo};
use aj_models::types::{
    AssistantContent, AssistantMessage, ErrorCategory, StopReason, TextContent, ThinkingContent,
    ToolCall, Usage,
};

use crate::common::{assert_content_eq, parse_sse, read_fixture, read_fixture_json};

const FIXTURE_DIR: &str = "openai-completions";

// ---------------------------------------------------------------------------
// Fixture model
// ---------------------------------------------------------------------------

/// Synthetic catalog entry used for replay.
///
/// The spec's round-trip invariant doesn't depend on cost or context
/// window, but [`replay_sse_events`] still needs a real [`ModelInfo`] to
/// stamp `provider`/`model` on the partial. We mirror a non-reasoning
/// GPT-4o-shaped entry so cost / finalize logic also exercises sensible
/// numbers.
fn fixture_model() -> ModelInfo {
    ModelInfo {
        custom_auth: None,
        provider_name: None,
        supports_tools: true,
        output: vec![aj_models::registry::InputModality::Text],
        id: "gpt-4o".into(),
        name: "GPT-4o".into(),
        family: None,
        api: "openai-completions".into(),
        provider: "openai".into(),
        base_url: "https://api.openai.com/v1".into(),
        reasoning: false,
        reasoning_options: Vec::new(),
        inherit_parent_context: false,
        supports_verbosity: false,
        default_verbosity: None,
        speed_modes: Vec::new(),
        default_speed: None,
        input: vec![InputModality::Text],
        cost: ModelCost {
            input: 2.5,
            output: 10.0,
            cache_read: 1.25,
            cache_write: 0.0,
            tiers: Vec::new(),
        },
        context_window: 128_000,
        max_tokens: 16_000,
    }
}

// ---------------------------------------------------------------------------
// Fixture loader
// ---------------------------------------------------------------------------

/// Load an OpenAI Chat Completions SSE fixture and decode each non-
/// terminal frame into a [`CreateChatCompletionStreamResponse`].
///
/// Skips `data: [DONE]` frames the way the live SDK's SSE filter does
/// (see `openai_sdk::client::Client::chat_completions_stream`); they
/// signal end-of-stream rather than a structural chunk.
fn load_sse(scenario: &str) -> Vec<CreateChatCompletionStreamResponse> {
    let path = format!("{FIXTURE_DIR}/{scenario}.sse");
    let raw = read_fixture(&path);
    parse_sse(&raw)
        .into_iter()
        .filter(|frame| frame.data.trim() != "[DONE]")
        .map(|frame| {
            serde_json::from_str(&frame.data).unwrap_or_else(|err| {
                panic!(
                    "fixture {path}: data line failed to deserialize as \
                     CreateChatCompletionStreamResponse: {err}\n\
                     event={}, data={}",
                    frame.event, frame.data
                )
            })
        })
        .collect()
}

fn load_request_json(scenario: &str) -> Value {
    read_fixture_json(format!("{FIXTURE_DIR}/{scenario}.request.json"))
}

// ---------------------------------------------------------------------------
// Canonical assistant messages — the source of truth per scenario.
//
// Each scenario's `canonical_*` builder produces the AssistantMessage we
// expect both: (a) the parser to return after replaying the fixture
// `.sse`, and (b) the serializer to project onto the fixture
// `.request.json`. Keeping a single in-test source of truth catches
// "fixture and code drifted" bugs that two separate expected values
// would mask.
//
// The `reasoning_text` scenario is special: drops `Thinking` blocks
// on outbound, so the canonical here is the *parsed* shape (with the
// thinking block) and the serialized form omits it. The semantic
// round-trip test asserts that drop directly.
// ---------------------------------------------------------------------------

fn canonical_text_only() -> AssistantMessage {
    let mut msg = AssistantMessage::empty();
    msg.api = "openai-completions".into();
    msg.provider = "openai".into();
    msg.model = "gpt-4o".into();
    msg.response_id = Some("chatcmpl_round_trip_text".into());
    msg.content = vec![AssistantContent::Text(TextContent {
        text: "Hello, world!".into(),
        text_signature: None,
    })];
    msg.usage = Usage {
        served_speed: None,
        input: 12,
        output: 5,
        cache_read: 0,
        cache_write: 0,
        total_tokens: 0,
        cost: Default::default(),
    };
    msg.stop_reason = StopReason::Stop;
    msg
}

fn canonical_tool_call() -> AssistantMessage {
    let mut msg = AssistantMessage::empty();
    msg.api = "openai-completions".into();
    msg.provider = "openai".into();
    msg.model = "gpt-4o".into();
    msg.response_id = Some("chatcmpl_round_trip_tool".into());
    msg.content = vec![
        AssistantContent::Text(TextContent {
            text: "I'll read that file.".into(),
            text_signature: None,
        }),
        AssistantContent::ToolCall(ToolCall {
            is_raw: false,
            id: "call_abc".into(),
            name: "read_file".into(),
            arguments: serde_json::json!({"path": "/tmp/x"}),
        }),
    ];
    msg.usage = Usage {
        served_speed: None,
        input: 30,
        output: 22,
        cache_read: 0,
        cache_write: 0,
        total_tokens: 0,
        cost: Default::default(),
    };
    msg.stop_reason = StopReason::ToolUse;
    msg
}

fn canonical_reasoning_text() -> AssistantMessage {
    let mut msg = AssistantMessage::empty();
    msg.api = "openai-completions".into();
    msg.provider = "openai".into();
    msg.model = "gpt-4o-r".into();
    msg.response_id = Some("chatcmpl_round_trip_reasoning".into());
    msg.content = vec![
        AssistantContent::Thinking(ThinkingContent {
            thinking: "let me think about this...".into(),
            thinking_signature: None,
            redacted: false,
        }),
        AssistantContent::Text(TextContent {
            text: "The answer is 42.".into(),
            text_signature: None,
        }),
    ];
    msg.usage = Usage {
        served_speed: None,
        input: 25,
        output: 18,
        cache_read: 0,
        cache_write: 0,
        total_tokens: 0,
        cost: Default::default(),
    };
    msg.stop_reason = StopReason::Stop;
    msg
}

// ---------------------------------------------------------------------------
// Per-scenario test shapes
//
// Each scenario produces three top-level test functions so failures in
// one shape don't mask failures in another.
// ---------------------------------------------------------------------------

fn run_parse_test(scenario: &str, canonical: AssistantMessage) {
    let events = load_sse(scenario);
    let parsed = replay_sse_events(&fixture_model(), events);
    assert_eq!(
        parsed.api, "openai-completions",
        "{scenario}: parsed api should mark openai-completions"
    );
    assert_eq!(
        parsed.stop_reason, canonical.stop_reason,
        "{scenario}: stop_reason mismatch"
    );
    assert_content_eq(&canonical, &parsed, &format!("parse:{scenario}"));
}

fn run_serialize_test(scenario: &str, canonical: AssistantMessage) {
    let param: ChatCompletionRequestMessage = assistant_message_to_request_item(&canonical)
        .expect("non-empty canonical assistant message must serialize to Some");
    let actual =
        serde_json::to_value(&param).expect("ChatCompletionRequestMessage serializes to JSON");
    let expected = load_request_json(scenario);
    assert_eq!(
        actual,
        expected,
        "serialize:{scenario}: ChatCompletionRequestMessage JSON does not match golden file.\n\
         actual:   {}\nexpected: {}",
        serde_json::to_string_pretty(&actual).unwrap(),
        serde_json::to_string_pretty(&expected).unwrap()
    );
}

fn run_semantic_roundtrip_test(scenario: &str, canonical: AssistantMessage) {
    let events = load_sse(scenario);
    let parsed = replay_sse_events(&fixture_model(), events);
    let param =
        assistant_message_to_request_item(&parsed).expect("parsed assistant message non-empty");
    let reparsed = parse_assistant_request_item(&param);
    // Semantic round-trip: the canonical message defines the structural
    // ground truth. Both `parsed` and `reparsed` should match it on the
    // preserved fields.
    assert_content_eq(&canonical, &parsed, &format!("rt-parse:{scenario}"));
    assert_content_eq(&canonical, &reparsed, &format!("rt-reparse:{scenario}"));
    // The `api` tag survives the projection so listeners can still tell
    // which provider produced the message after a round-trip.
    assert_eq!(reparsed.api, "openai-completions");
}

/// Variant of [`run_semantic_roundtrip_test`] that asserts the
/// explicit drop of reasoning content.
///
/// Used only by the `reasoning_text` scenario: the parsed message holds
/// a `Thinking` block, but `assistant_message_to_request_item` strips it
/// (the Chat Completions request shape has no `reasoning_content` field
/// the API will accept), and the reparsed message therefore contains
/// only the non-thinking blocks. This drop is the reason reasoning is
/// "deliberately not preserved" on this provider.
fn run_semantic_roundtrip_drops_reasoning(scenario: &str, canonical: AssistantMessage) {
    let events = load_sse(scenario);
    let parsed = replay_sse_events(&fixture_model(), events);
    assert_content_eq(&canonical, &parsed, &format!("rt-parse:{scenario}"));

    let param =
        assistant_message_to_request_item(&parsed).expect("parsed assistant message non-empty");
    let reparsed = parse_assistant_request_item(&param);

    // The expected post-round-trip content is the canonical content with
    // every `Thinking` block filtered out. Any other block kind must
    // survive untouched, so we synthesize a stripped-canonical message
    // and compare against it block-for-block.
    let mut stripped = canonical.clone();
    stripped
        .content
        .retain(|b| !matches!(b, AssistantContent::Thinking(_)));
    assert!(
        !stripped.content.is_empty(),
        "fixture must keep at least one non-thinking block so the drop is observable"
    );
    assert_content_eq(&stripped, &reparsed, &format!("rt-reparse:{scenario}"));

    // And confirm that `parsed` actually carried a thinking block — if
    // the streaming parser ever stops surfacing `reasoning_content`, the
    // drop assertion above would silently turn into a tautology.
    assert!(
        parsed
            .content
            .iter()
            .any(|b| matches!(b, AssistantContent::Thinking(_))),
        "parsed message should contain a Thinking block from reasoning_content"
    );
}

// ---------------------------------------------------------------------------
// text_only scenario
// ---------------------------------------------------------------------------

#[test]
fn parse_text_only() {
    run_parse_test("text_only", canonical_text_only());
}

#[test]
fn serialize_text_only() {
    run_serialize_test("text_only", canonical_text_only());
}

#[test]
fn semantic_roundtrip_text_only() {
    run_semantic_roundtrip_test("text_only", canonical_text_only());
}

// ---------------------------------------------------------------------------
// tool_call scenario
// ---------------------------------------------------------------------------

#[test]
fn parse_tool_call() {
    run_parse_test("tool_call", canonical_tool_call());
}

#[test]
fn serialize_tool_call() {
    run_serialize_test("tool_call", canonical_tool_call());
}

#[test]
fn semantic_roundtrip_tool_call() {
    run_semantic_roundtrip_test("tool_call", canonical_tool_call());
}

// ---------------------------------------------------------------------------
// reasoning_text scenario
//
// Reasoning is explicitly listed as deliberately not preserved for
// this provider (the public API does not accept `reasoning_content`
// on input). The
// three test shapes here verify (a) the streaming parser does capture
// reasoning_content into a Thinking block, (b) the request projection
// drops it, and (c) the round-trip degrades gracefully — no panic, no
// orphan blocks, just the non-thinking content surviving.
// ---------------------------------------------------------------------------

#[test]
fn parse_reasoning_text() {
    run_parse_test("reasoning_text", canonical_reasoning_text());
}

#[test]
fn serialize_reasoning_text() {
    run_serialize_test("reasoning_text", canonical_reasoning_text());
}

#[test]
fn semantic_roundtrip_reasoning_text() {
    run_semantic_roundtrip_drops_reasoning("reasoning_text", canonical_reasoning_text());
}

// ---------------------------------------------------------------------------
// Error, truncation, and usage exit scenarios
//
// An errored or truncated turn is never serialized back into a request
// item. Those scenarios pin classification and preserved partial content.
// The usage scenario replays complete and prefix forms of the captured
// stream to pin the ordering, harvesting, and pricing at stream exit.
// ---------------------------------------------------------------------------

/// Replay an SSE fixture and return the finalized message.
fn replay_fixture(scenario: &str) -> AssistantMessage {
    replay_sse_events(&fixture_model(), load_sse(scenario))
}

fn first_text(msg: &AssistantMessage) -> &str {
    match msg.content.first() {
        Some(AssistantContent::Text(t)) => &t.text,
        other => panic!("expected leading Text block, got {other:?}"),
    }
}

#[test]
fn truncated_stream_is_transient_error() {
    // A stream that ends with no `finish_reason` chunk (and no `[DONE]`)
    // is a mid-flight drop. The usage-only chunk comes after the finish
    // chunk, so this prefix cannot have usage to harvest.
    let parsed = replay_fixture("truncated");
    assert_eq!(parsed.stop_reason, StopReason::Error);
    assert_eq!(
        parsed.error.as_ref().map(|e| e.category),
        Some(ErrorCategory::Transient)
    );
    assert_eq!(first_text(&parsed), "This answer was cut o");
    assert_eq!(parsed.usage.input, 0);
    assert_eq!(parsed.usage.output, 0);
    assert_eq!(parsed.usage.cache_read, 0);
    assert_eq!(parsed.usage.cache_write, 0);
    assert_eq!(parsed.usage.total_tokens, 0);
    assert_eq!(
        parsed.usage.total_tokens,
        parsed.usage.input
            + parsed.usage.output
            + parsed.usage.cache_read
            + parsed.usage.cache_write
    );
    assert_eq!(parsed.usage.cost.total, 0.0);
}

#[test]
fn usage_arrives_only_after_the_finish_chunk() {
    let mut before_usage = load_sse("text_only");
    let usage = before_usage.pop().expect("text fixture has a usage chunk");
    assert!(
        usage.choices.is_empty() && usage.usage.is_some(),
        "the final decoded frame must be the usage-only chunk"
    );
    assert!(
        before_usage.last().is_some_and(|chunk| chunk
            .choices
            .iter()
            .any(|choice| choice.finish_reason.is_some())),
        "the usage-only chunk must follow the finish_reason chunk"
    );

    let finished = replay_sse_events(&fixture_model(), before_usage);
    assert_eq!(finished.stop_reason, StopReason::Stop);
    assert_eq!(
        (
            finished.usage.input,
            finished.usage.output,
            finished.usage.cache_read,
            finished.usage.cache_write,
            finished.usage.total_tokens,
        ),
        (0, 0, 0, 0, 0)
    );
    assert_eq!(finished.usage.cost.total, 0.0);

    let complete = replay_fixture("text_only");
    assert_eq!(complete.usage.input, 12);
    assert_eq!(complete.usage.output, 5);
    assert_eq!(complete.usage.cache_read, 0);
    assert_eq!(complete.usage.cache_write, 0);
    assert_eq!(complete.usage.total_tokens, 17);
    let expected = 12.0 * 2.5 / 1_000_000.0 + 5.0 * 10.0 / 1_000_000.0;
    assert!(
        (complete.usage.cost.total - expected).abs() < 1e-12,
        "the completed stream is priced from trailing wire usage: got {}, expected {expected}",
        complete.usage.cost.total
    );
}

#[test]
fn content_filter_finish_is_classified_error() {
    // A `finish_reason: content_filter` chunk finalizes as a
    // content-filter error rather than a successful stop.
    let parsed = replay_fixture("content_filter");
    assert_eq!(parsed.stop_reason, StopReason::Error);
    assert_eq!(
        parsed.error.as_ref().map(|e| e.category),
        Some(ErrorCategory::ContentFilter)
    );
    assert_eq!(first_text(&parsed), "Here is the first part");
}
