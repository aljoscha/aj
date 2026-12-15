use std::pin::Pin;

use eventsource_stream::Eventsource;
use futures::{Stream, StreamExt};
use reqwest::{Client as ReqwestClient, StatusCode};
use thiserror::Error;

mod websocket;
pub use websocket::ResponsesConnection;

use crate::types::chat_completions::{
    CreateChatCompletionRequest, CreateChatCompletionResponse, CreateChatCompletionStreamResponse,
};
use crate::types::common::{ApiError, ApiErrorResponse};
use crate::types::responses::{
    CreateResponseRequest, Response as ResponsesResponse, ResponseStreamEvent,
};

const OPENAI_API_BASE_URL: &str = "https://api.openai.com/v1";

/// Log an outgoing request URL and JSON body at `DEBUG` level. Gated
/// on `tracing::enabled!` so callers don't pay the serialization cost
/// when debug logging is disabled.
fn debug_log_request<T: serde::Serialize>(url: &str, body: &T) {
    if !tracing::enabled!(tracing::Level::DEBUG) {
        return;
    }
    match serde_json::to_string(body) {
        Ok(json) => tracing::debug!(
            url = %url,
            body = %json,
            "openai-sdk: outgoing request",
        ),
        Err(err) => tracing::debug!(
            url = %url,
            "openai-sdk: outgoing request (body serialization failed: {err})",
        ),
    }
}

pub struct Client {
    client: ReqwestClient,
    api_key: String,
    base_url: String,
    /// Extra request headers merged into every outgoing call.
    /// Used by the Responses provider for session-correlation
    /// headers (`session_id`, `x-client-request-id`).
    extra_headers: Vec<(String, String)>,
}

impl Client {
    pub fn new(base_url: Option<String>, api_key: String) -> Self {
        Self::with_http_client(base_url, api_key, ReqwestClient::new())
    }

    /// Use a caller-owned transport while keeping request identity on this client.
    /// Shared transports should not carry account- or endpoint-specific defaults.
    pub fn with_http_client(
        base_url: Option<String>,
        api_key: String,
        client: ReqwestClient,
    ) -> Self {
        let base_url = base_url.unwrap_or_else(|| OPENAI_API_BASE_URL.to_string());
        let base_url = base_url.trim_end_matches('/').to_string();

        Self {
            client,
            api_key,
            base_url,
            extra_headers: Vec::new(),
        }
    }

    /// Add a header to be sent with every request.
    pub fn with_extra_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.extra_headers.push((name.into(), value.into()));
        self
    }

    fn apply_request_headers(
        &self,
        mut builder: reqwest::RequestBuilder,
    ) -> reqwest::RequestBuilder {
        if !self.api_key.is_empty() {
            builder = builder.bearer_auth(&self.api_key);
        }
        for (name, value) in &self.extra_headers {
            builder = builder.header(name.as_str(), value.as_str());
        }
        builder
    }

    pub fn base_url(&self) -> String {
        self.base_url.clone()
    }

    pub async fn chat_completions(
        &self,
        request: CreateChatCompletionRequest,
    ) -> Result<CreateChatCompletionResponse, ClientError> {
        let url = format!("{}/chat/completions", self.base_url);
        debug_log_request(&url, &request);
        let request_builder = self.apply_request_headers(self.client.post(&url).json(&request));

        let response = request_builder.send().await?;

        let status = response.status();
        if status == StatusCode::OK {
            let json_text = response.text().await?;
            let response = serde_json::from_str(&json_text).map_err(|err| {
                ClientError::ParseError(format!("could not parse response body: {err}"))
            })?;
            return Ok(response);
        }

        let http_status = status.as_u16();
        let retry_after = retry_after_header(&response);
        let error_text = response.text().await?;
        Err(classify_error_response(
            status,
            http_status,
            retry_after,
            error_text,
        ))
    }

    pub async fn chat_completions_stream(
        &self,
        mut request: CreateChatCompletionRequest,
    ) -> Result<
        Pin<Box<dyn Stream<Item = Result<CreateChatCompletionStreamResponse, ClientError>> + Send>>,
        ClientError,
    > {
        request.stream = Some(true);

        let url = format!("{}/chat/completions", self.base_url);
        debug_log_request(&url, &request);
        let request_builder = self.apply_request_headers(self.client.post(&url).json(&request));

        let response = request_builder.send().await?;

        let status = response.status();
        if status == StatusCode::OK {
            return Ok(parse_sse_stream::<CreateChatCompletionStreamResponse>(
                response,
            ));
        }

        let http_status = status.as_u16();
        let retry_after = retry_after_header(&response);
        let error_text = response.text().await?;
        Err(classify_error_response(
            status,
            http_status,
            retry_after,
            error_text,
        ))
    }

    pub async fn responses(
        &self,
        request: CreateResponseRequest,
    ) -> Result<ResponsesResponse, ClientError> {
        let url = format!("{}/responses", self.base_url);
        debug_log_request(&url, &request);
        let request_builder = self.apply_request_headers(self.client.post(&url).json(&request));

        let response = request_builder.send().await?;

        let status = response.status();
        if status == StatusCode::OK {
            let json_text = response.text().await?;
            let response = serde_json::from_str(&json_text).map_err(|err| {
                ClientError::ParseError(format!("could not parse response body: {err}"))
            })?;
            return Ok(response);
        }

        let http_status = status.as_u16();
        let retry_after = retry_after_header(&response);
        let error_text = response.text().await?;
        Err(classify_error_response(
            status,
            http_status,
            retry_after,
            error_text,
        ))
    }

    pub async fn responses_stream(
        &self,
        request: CreateResponseRequest,
    ) -> Result<
        Pin<Box<dyn Stream<Item = Result<ResponseStreamEvent, ClientError>> + Send>>,
        ClientError,
    > {
        self.responses_stream_at_path("/responses", request).await
    }

    /// Stream the Codex Responses endpoint at `{base_url}/codex/responses`.
    ///
    /// The wire format and SSE event shape are identical to
    /// [`responses_stream`](Self::responses_stream); only the URL path
    /// differs. Codex-specific headers (`chatgpt-account-id`,
    /// `originator`, `User-Agent`, `OpenAI-Beta`) are expected to be
    /// installed on the [`Client`] via
    /// [`with_extra_header`](Self::with_extra_header) before the call.
    pub async fn codex_responses_stream(
        &self,
        request: CreateResponseRequest,
    ) -> Result<
        Pin<Box<dyn Stream<Item = Result<ResponseStreamEvent, ClientError>> + Send>>,
        ClientError,
    > {
        self.responses_stream_at_path("/codex/responses", request)
            .await
    }

    /// Shared implementation behind [`responses_stream`] and
    /// [`codex_responses_stream`]: the two endpoints differ only in
    /// URL path; the request body, header machinery, and SSE parser
    /// are identical.
    async fn responses_stream_at_path(
        &self,
        path: &str,
        mut request: CreateResponseRequest,
    ) -> Result<
        Pin<Box<dyn Stream<Item = Result<ResponseStreamEvent, ClientError>> + Send>>,
        ClientError,
    > {
        request.stream = Some(true);

        let url = format!("{}{}", self.base_url, path);
        debug_log_request(&url, &request);
        let request_builder = self.apply_request_headers(self.client.post(&url).json(&request));

        let response = request_builder.send().await?;

        let status = response.status();
        if status == StatusCode::OK {
            return Ok(parse_sse_stream::<ResponseStreamEvent>(response));
        }

        let http_status = status.as_u16();
        let retry_after = retry_after_header(&response);
        let error_text = response.text().await?;
        Err(classify_error_response(
            status,
            http_status,
            retry_after,
            error_text,
        ))
    }
}

/// Turn a 2xx streaming HTTP response into a stream of parsed SSE events.
///
/// The consumer must distinguish three channels:
/// - a transport-level read error is surfaced as
///   [`ClientError::InternalError`].
/// - the `[DONE]` sentinel is dropped, not yielded (see [`parse_sse_event`]).
///   The stream itself ends when the server closes the connection or the
///   consumer stops polling at its own terminal event.
/// - a protocol-level `error` event is not a transport error. It
///   deserializes into the event type (e.g. `ResponseStreamEvent::Error`)
///   and is yielded as `Ok` for the consumer to classify.
fn parse_sse_stream<T>(
    response: reqwest::Response,
) -> Pin<Box<dyn Stream<Item = Result<T, ClientError>> + Send>>
where
    T: serde::de::DeserializeOwned + Send + 'static,
{
    response
        .bytes_stream()
        .eventsource()
        .filter_map(|event| async move {
            match event {
                Ok(event) => parse_sse_event(&event.data),
                Err(e) => Some(Err(ClientError::InternalError(e.to_string()))),
            }
        })
        .boxed()
}

/// Parse one SSE `data` payload into a stream item.
///
/// `None` means the payload yields no item: the `[DONE]` sentinel is the
/// Chat Completions terminator, and is accepted harmlessly on the
/// Responses path too, where completion is instead signaled by a
/// `response.completed` event. `None` does not end the stream; the caller
/// filters it out and keeps reading until the connection closes. A payload
/// that isn't the expected event shape becomes [`ClientError::ParseError`].
fn parse_sse_event<T: serde::de::DeserializeOwned>(data: &str) -> Option<Result<T, ClientError>> {
    if data == "[DONE]" {
        return None;
    }
    match serde_json::from_str::<T>(data) {
        Ok(event) => Some(Ok(event)),
        Err(err) => Some(Err(ClientError::ParseError(format!(
            "could not parse server-sent event {data}: {err}"
        )))),
    }
}

/// Extract the raw `Retry-After` header value, if present and printable.
fn retry_after_header(response: &reqwest::Response) -> Option<String> {
    response
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
}

/// Map a non-success HTTP response into a [`ClientError`].
///
/// `error_text` is the already-read response body. A client/server
/// error becomes a structured [`ClientError::ApiError`] (with a
/// synthetic [`ApiError`] when the body isn't the expected shape) and
/// carries the status plus `Retry-After` for the retry layer. Any other
/// non-success status maps to [`ClientError::InternalError`].
fn classify_error_response(
    status: StatusCode,
    http_status: u16,
    retry_after: Option<String>,
    error_text: String,
) -> ClientError {
    if status.is_client_error() || status.is_server_error() {
        let error = match serde_json::from_str::<ApiErrorResponse>(&error_text) {
            Ok(error_response) => error_response.error,
            Err(_) => ApiError {
                message: format!("request failed ({status}): {error_text}"),
                r#type: None,
                param: None,
                code: None,
            },
        };
        ClientError::ApiError {
            error,
            http_status,
            retry_after,
        }
    } else {
        ClientError::InternalError(format!("unexpected status code ({status}): {error_text}"))
    }
}

#[derive(Debug, Error)]
pub enum ClientError {
    #[error("{error} (http {http_status})")]
    ApiError {
        #[source]
        error: ApiError,
        http_status: u16,
        /// Raw `Retry-After` header value, if present.
        retry_after: Option<String>,
    },
    #[error("{0}")]
    TransportError(#[from] reqwest::Error),
    #[error("{0}")]
    ParseError(String),
    #[error("{0}")]
    InternalError(String),
}

impl ClientError {
    /// HTTP status of the originating response, when this error came
    /// from a server response. `None` for transport / parse / internal
    /// failures.
    pub fn http_status(&self) -> Option<u16> {
        match self {
            Self::ApiError { http_status, .. } => Some(*http_status),
            _ => None,
        }
    }

    /// Raw `Retry-After` header value from the originating response.
    pub fn retry_after(&self) -> Option<&str> {
        match self {
            Self::ApiError { retry_after, .. } => retry_after.as_deref(),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authentication_is_omitted_only_for_an_empty_key() {
        for (key, expected) in [("", None), ("secret", Some("Bearer secret"))] {
            let client = Client::new(None, key.into()).with_extra_header("x-test", "preserved");
            let request = client
                .apply_request_headers(client.client.post("http://localhost/responses"))
                .build()
                .unwrap();
            assert_eq!(
                request
                    .headers()
                    .get(reqwest::header::AUTHORIZATION)
                    .map(|value| value.to_str().unwrap()),
                expected
            );
            assert_eq!(request.headers()["x-test"], "preserved");
        }
    }

    #[test]
    fn captured_llama_cpp_streams_decode_without_fallback() {
        use crate::types::responses::{ResponseOutputItem, ResponseStatus};

        for (fixture, is_tool) in [
            (include_str!("../tests/fixtures/llama-cpp-text.sse"), false),
            (include_str!("../tests/fixtures/llama-cpp-tool.sse"), true),
        ] {
            let mut reasoning = String::new();
            let mut text = String::new();
            let mut arguments = String::new();
            let mut created = false;
            let mut in_progress = false;
            let mut completed = false;
            let mut reasoning_done = false;
            let mut tool_done = false;
            for data in fixture
                .lines()
                .filter_map(|line| line.strip_prefix("data: "))
            {
                let event = parse_sse_event::<ResponseStreamEvent>(data)
                    .unwrap()
                    .unwrap();
                match event {
                    ResponseStreamEvent::Other(value) => panic!("untyped event: {value}"),
                    ResponseStreamEvent::ResponseCreated {
                        response,
                        sequence_number,
                    } => {
                        assert_eq!(sequence_number, 0);
                        assert_eq!(response.status, Some(ResponseStatus::InProgress));
                        assert!(!response.id.is_empty());
                        created = true;
                    }
                    ResponseStreamEvent::ResponseInProgress { .. } => in_progress = true,
                    ResponseStreamEvent::ReasoningTextDelta { delta, .. } => {
                        reasoning.push_str(&delta)
                    }
                    ResponseStreamEvent::OutputTextDelta { delta, .. } => text.push_str(&delta),
                    ResponseStreamEvent::FunctionCallArgumentsDelta { delta, .. } => {
                        arguments.push_str(&delta)
                    }
                    ResponseStreamEvent::OutputItemAdded { item, .. } => {
                        assert!(!matches!(item, ResponseOutputItem::Other(_)));
                    }
                    ResponseStreamEvent::OutputItemDone { item, .. } => match item {
                        ResponseOutputItem::Reasoning {
                            summary,
                            content,
                            encrypted_content,
                            ..
                        } => {
                            assert!(summary.is_empty());
                            assert_eq!(encrypted_content.as_deref(), Some(""));
                            let content = content.unwrap();
                            assert!(content.iter().all(|part| part.r#type == "reasoning_text"));
                            assert_eq!(
                                content
                                    .iter()
                                    .map(|part| part.text.as_str())
                                    .collect::<String>(),
                                reasoning
                            );
                            reasoning_done = true;
                        }
                        ResponseOutputItem::FunctionCall {
                            name,
                            arguments: done,
                            call_id,
                            ..
                        } => {
                            assert_eq!(name, "lookup_weather");
                            assert!(!call_id.is_empty());
                            assert_eq!(done, arguments);
                            assert_eq!(
                                serde_json::from_str::<serde_json::Value>(&done).unwrap(),
                                serde_json::json!({"city":"Berlin"})
                            );
                            tool_done = true;
                        }
                        ResponseOutputItem::Other(value) => panic!("untyped item: {value}"),
                        _ => {}
                    },
                    ResponseStreamEvent::ResponseCompleted { response, .. } => {
                        assert_eq!(response.status, Some(ResponseStatus::Completed));
                        assert_eq!(response.model, "qwen3.8-27b");
                        assert_eq!(response.output_text(), text);
                        assert!(
                            response
                                .output
                                .iter()
                                .all(|item| !matches!(item, ResponseOutputItem::Other(_)))
                        );
                        let usage = response.usage.unwrap();
                        assert!(usage.input_tokens > 0 && usage.output_tokens > 0);
                        assert_eq!(usage.total_tokens, usage.input_tokens + usage.output_tokens);
                        assert!(usage.output_tokens_details.is_none());
                        completed = true;
                    }
                    _ => {}
                }
            }
            assert!(created && in_progress && completed && reasoning_done);
            assert!(!reasoning.is_empty());
            assert_eq!(tool_done, is_tool);
            assert_eq!(text, if is_tool { "" } else { "hello" });
        }
    }

    #[test]
    fn explicit_sequence_numbers_are_preserved() {
        let data = r#"{"type":"response.reasoning_text.delta","delta":"hi","item_id":"rs_1","output_index":0,"content_index":0,"sequence_number":42}"#;
        assert!(matches!(
            parse_sse_event::<ResponseStreamEvent>(data)
                .unwrap()
                .unwrap(),
            ResponseStreamEvent::ReasoningTextDelta {
                sequence_number: 42,
                ..
            }
        ));
    }

    #[test]
    fn classify_error_response_structures_a_client_error() {
        // Both the non-streaming and streaming entry points route
        // non-2xx responses through this helper, so a structured error
        // with status + Retry-After is the shared contract.
        let body = r#"{"error":{"message":"slow down","type":"rate_limit_error"}}"#;
        let err = classify_error_response(
            StatusCode::TOO_MANY_REQUESTS,
            429,
            Some("5".to_string()),
            body.to_string(),
        );
        assert_eq!(err.http_status(), Some(429));
        assert_eq!(err.retry_after(), Some("5"));
        assert!(err.to_string().contains("slow down"), "got: {err}");
    }

    #[test]
    fn classify_error_response_synthesizes_unparseable_body() {
        let err = classify_error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            500,
            None,
            "upstream boom".to_string(),
        );
        assert_eq!(err.http_status(), Some(500));
        assert!(err.to_string().contains("upstream boom"), "got: {err}");
    }

    #[test]
    fn parse_sse_event_handles_done_parse_and_error() {
        // The body both streaming endpoints share via parse_sse_stream:
        // [DONE] yields nothing, a well-formed payload parses, and a
        // malformed one becomes a ParseError.
        assert!(parse_sse_event::<serde_json::Value>("[DONE]").is_none());

        let ok = parse_sse_event::<serde_json::Value>(r#"{"hello":"world"}"#)
            .expect("a non-sentinel payload yields an item")
            .expect("valid JSON parses");
        assert_eq!(ok, serde_json::json!({"hello": "world"}));

        let err = parse_sse_event::<serde_json::Value>("not json")
            .expect("a non-sentinel payload yields an item")
            .expect_err("invalid JSON is a ParseError");
        assert!(matches!(err, ClientError::ParseError(_)), "got: {err}");
        // The message format is contractual (the consumer logs it), so
        // pin its prefix against silent drift.
        assert!(
            err.to_string()
                .starts_with("could not parse server-sent event not json:"),
            "got: {err}"
        );
    }
}
