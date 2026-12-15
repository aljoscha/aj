//! Responses WebSocket transport. The caller owns continuation and retry policy.

use std::time::Duration;

use futures::{SinkExt, StreamExt};
use reqwest::{StatusCode, Upgraded, header};
use serde_json::Value;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::{
    Error, Message,
    handshake::{client::generate_key, derive_accept_key},
    protocol::Role,
};

use super::{
    ApiError, Client, ClientError, CreateResponseRequest, ResponseStreamEvent,
    classify_error_response, retry_after_header,
};

impl Client {
    /// Connect to `/responses`, or `/codex/responses` with the Codex WebSocket
    /// beta header. Accepts HTTP(S) and WS(S) base URLs. Uses the system TLS
    /// and proxy settings, not the caller's pooled HTTP transport.
    pub async fn connect_responses(&self, codex: bool) -> Result<ResponsesConnection, ClientError> {
        let path = if codex {
            "/codex/responses"
        } else {
            "/responses"
        };
        let url = match self.base_url.split_once("://") {
            Some(("ws", host)) => format!("http://{host}{path}"),
            Some(("wss", host)) => format!("https://{host}{path}"),
            _ => format!("{}{path}", self.base_url),
        };

        // A normal pooled HTTPS connection may negotiate HTTP/2. WebSocket
        // Upgrade needs HTTP/1.1, including through system proxies.
        let http = reqwest::Client::builder()
            .http1_only()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(10))
            .build()?;
        let key = generate_key();
        let mut request = self
            .apply_request_headers(http.get(url))
            .header(header::CONNECTION, "Upgrade")
            .header(header::UPGRADE, "websocket")
            .header(header::SEC_WEBSOCKET_VERSION, "13")
            .header(header::SEC_WEBSOCKET_KEY, &key)
            .build()?;
        if codex {
            request.headers_mut().insert(
                "openai-beta",
                header::HeaderValue::from_static("responses_websockets=2026-02-06"),
            );
        }
        let response = http.execute(request).await?;
        let status = response.status();
        if status != StatusCode::SWITCHING_PROTOCOLS {
            return Err(classify_error_response(
                status,
                status.as_u16(),
                retry_after_header(&response),
                response.text().await?,
            ));
        }
        let headers = response.headers();
        let has_token = |name, token: &str| {
            headers
                .get_all(name)
                .iter()
                .filter_map(|v| v.to_str().ok())
                .flat_map(|s| s.split(','))
                .any(|v| v.trim().eq_ignore_ascii_case(token))
        };
        if !has_token(header::UPGRADE, "websocket")
            || !has_token(header::CONNECTION, "upgrade")
            || !headers
                .get(header::SEC_WEBSOCKET_ACCEPT)
                .is_some_and(|v| v == &derive_accept_key(key.as_bytes()))
            || headers.contains_key(header::SEC_WEBSOCKET_EXTENSIONS)
            || headers.contains_key(header::SEC_WEBSOCKET_PROTOCOL)
        {
            return Err(ClientError::InternalError(
                "invalid WebSocket upgrade".into(),
            ));
        }
        let socket =
            WebSocketStream::from_raw_socket(response.upgrade().await?, Role::Client, None).await;
        Ok(ResponsesConnection {
            socket,
            codex,
            state: State::Idle,
        })
    }
}

/// A single Responses lane. Drain each response through its terminal event
/// before calling [`Self::create`] again. Drop the connection on cancellation.
pub struct ResponsesConnection {
    socket: WebSocketStream<Upgraded>,
    codex: bool,
    state: State,
}

enum State {
    Idle,
    Streaming,
    // Set *before* awaiting I/O. Cancelling a send or read must not leave a
    // partially consumed response available for a subsequent request.
    Unusable,
}

impl ResponsesConnection {
    /// Drive automatic pong replies until the idle socket must be discarded.
    /// Cancel this future to resume using the connection.
    pub async fn wait_until_unusable(&mut self) {
        while matches!(self.state, State::Idle) {
            match self.socket.next().await {
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                // Even a data frame is unsafe: it cannot belong to the next request.
                _ => self.state = State::Unusable,
            }
        }
    }

    pub async fn create(&mut self, request: &CreateResponseRequest) -> Result<(), ClientError> {
        if !matches!(self.state, State::Idle) {
            return Err(ClientError::InternalError(
                "Responses connection is not idle".into(),
            ));
        }
        let mut payload =
            serde_json::to_value(request).map_err(|e| ClientError::ParseError(e.to_string()))?;
        let fields = payload.as_object_mut().expect("request is an object");
        fields.insert("type".into(), "response.create".into());
        fields.remove("background");
        if self.codex {
            fields.insert("stream".into(), true.into());
        } else {
            fields.remove("stream");
            fields.remove("stream_options");
        }
        self.state = State::Unusable;
        self.socket
            .send(Message::text(payload.to_string()))
            .await
            .map_err(socket_error)?;
        self.state = State::Streaming;
        Ok(())
    }

    pub async fn next_event(&mut self) -> Result<ResponseStreamEvent, ClientError> {
        if !matches!(self.state, State::Streaming) {
            return Err(ClientError::InternalError("no response in progress".into()));
        }
        self.state = State::Unusable;
        let text = loop {
            match self.socket.next().await.transpose().map_err(socket_error)? {
                Some(Message::Text(text)) => break text,
                // Tungstenite queues the automatic Pong and flushes it on read.
                Some(Message::Ping(_) | Message::Pong(_)) => continue,
                Some(Message::Close(_)) | None => {
                    return Err(ClientError::InternalError(
                        "WebSocket closed before response completed".into(),
                    ));
                }
                _ => {
                    return Err(ClientError::ParseError(
                        "unexpected binary WebSocket frame".into(),
                    ));
                }
            }
        };
        let event: ResponseStreamEvent = serde_json::from_str(&text)
            .map_err(|e| ClientError::ParseError(format!("invalid Responses event: {e}")))?;
        self.state = match &event {
            ResponseStreamEvent::ResponseCompleted { .. }
            | ResponseStreamEvent::ResponseFailed { .. }
            | ResponseStreamEvent::ResponseIncomplete { .. }
            | ResponseStreamEvent::Error { .. } => State::Idle,
            ResponseStreamEvent::Other(value) if value["type"] == "response.done" => State::Idle,
            ResponseStreamEvent::Other(value) if value["type"] == "error" => {
                self.state = State::Idle;
                return Err(wrapped_error(value, &text));
            }
            _ => State::Streaming,
        };
        Ok(event)
    }
}

fn socket_error(e: Error) -> ClientError {
    ClientError::InternalError(format!("Responses WebSocket: {e}"))
}

// Unlike SSE errors, WebSocket rejections wrap a provider error and may carry
// HTTP metadata. Keep the original payload for provider-specific diagnostics.
fn wrapped_error(value: &Value, text: &str) -> ClientError {
    let error = &value["error"];
    let http_status = value
        .get("status")
        .or_else(|| value.get("status_code"))
        .and_then(Value::as_u64)
        .and_then(|v| u16::try_from(v).ok())
        .unwrap_or(400);
    let retry_after = [&error["headers"], &value["headers"]]
        .into_iter()
        .find_map(|headers| {
            let (_, value) = headers
                .as_object()?
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("retry-after"))?;
            match value {
                Value::String(s) => Some(s.clone()),
                Value::Number(n) => Some(n.to_string()),
                _ => None,
            }
        });
    ClientError::ApiError {
        error: ApiError {
            code: error["code"].as_str().map(str::to_owned),
            r#type: error["type"].as_str().map(str::to_owned),
            param: error["param"].as_str().map(str::to_owned),
            message: text.to_owned(),
        },
        http_status,
        retry_after,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::{TcpListener, TcpStream};
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

    async fn pair(codex: bool) -> (ResponsesConnection, WebSocketStream<TcpStream>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let scheme = if codex { "http" } else { "ws" };
        let url = format!("{scheme}://{}/v1", listener.local_addr().unwrap());
        let client = Client::new(Some(url), "token".into())
            .with_extra_header("session_id", "sid")
            .with_extra_header("OpenAI-Beta", "responses=experimental");
        let accept = async {
            let (stream, _) = listener.accept().await.unwrap();
            #[allow(clippy::result_large_err)]
            let check = |req: &Request, response: Response| {
                assert_eq!(req.headers()["authorization"], "Bearer token");
                assert_eq!(req.headers()["session_id"], "sid");
                if codex {
                    assert_eq!(req.uri().path(), "/v1/codex/responses");
                    assert_eq!(
                        req.headers()["openai-beta"],
                        "responses_websockets=2026-02-06"
                    );
                } else {
                    assert_eq!(req.uri().path(), "/v1/responses");
                    assert_eq!(req.headers()["openai-beta"], "responses=experimental");
                }
                Ok(response)
            };
            tokio_tungstenite::accept_hdr_async(stream, check)
                .await
                .unwrap()
        };
        let (connection, server) = tokio::join!(client.connect_responses(codex), accept);
        (connection.unwrap(), server)
    }

    #[tokio::test]
    async fn malformed_upgrade_cannot_receive_input() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let client = Client::new(Some(url), String::new());
        let reject = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut lines = BufReader::new(&mut stream).lines();
            while !lines.next_line().await.unwrap().unwrap().is_empty() {}
            stream.write_all(b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: invalid\r\n\r\n").await.unwrap();
        };
        let (result, ()) = tokio::join!(client.connect_responses(false), reject);
        assert!(
            matches!(result, Err(ClientError::InternalError(message)) if message == "invalid WebSocket upgrade")
        );
    }

    #[tokio::test]
    async fn exclusive_lane_reuses_connection_after_terminal_only() {
        for codex in [false, true] {
            let (mut client, mut server) = pair(codex).await;
            let mut request = CreateResponseRequest {
                model: "test".into(),
                stream: Some(true),
                background: Some(false),
                ..Default::default()
            };
            for id in ["one", "two"] {
                assert!(client.next_event().await.is_err());
                client.create(&request).await.unwrap();
                assert!(client.create(&request).await.is_err());
                let text = server.next().await.unwrap().unwrap().into_text().unwrap();
                let body: Value = serde_json::from_str(&text).unwrap();
                assert_eq!(body["type"], "response.create");
                assert_eq!(body["model"], "test");
                assert_eq!(body.get("stream"), codex.then_some(&Value::Bool(true)));
                assert!(body.get("background").is_none());
                assert_eq!(
                    body["previous_response_id"].as_str(),
                    request.previous_response_id.as_deref()
                );

                server
                    .send(Message::Ping(Default::default()))
                    .await
                    .unwrap();
                server
                    .send(Message::text(r#"{"type":"future.event"}"#))
                    .await
                    .unwrap();
                let done = serde_json::json!({"type":"response.completed", "response":{"id":id,"object":"response"}});
                server.send(Message::text(done.to_string())).await.unwrap();
                assert!(matches!(
                    client.next_event().await.unwrap(),
                    ResponseStreamEvent::Other(_)
                ));
                assert!(client.create(&request).await.is_err());
                let ResponseStreamEvent::ResponseCompleted { response, .. } =
                    client.next_event().await.unwrap()
                else {
                    panic!("missing completion")
                };
                assert_eq!(response.id, id);
                request.previous_response_id = Some(response.id);
                assert!(matches!(
                    server.next().await.unwrap().unwrap(),
                    Message::Pong(_)
                ));
            }
        }
    }

    #[tokio::test]
    async fn wrapped_rejections_preserve_code_body_and_retry_metadata() {
        let (mut client, mut server) = pair(true).await;
        for (frame, code, status, retry) in [
            (
                r#"{"type":"error","error":{"code":"previous_response_not_found"}}"#,
                "previous_response_not_found",
                400,
                None,
            ),
            (
                r#"{"type":"error","status_code":429,"error":{"code":"rate_limit_exceeded","message":"slow down","headers":{"Retry-After":7}}}"#,
                "rate_limit_exceeded",
                429,
                Some("7"),
            ),
        ] {
            client.create(&Default::default()).await.unwrap();
            server.next().await.unwrap().unwrap();
            server.send(Message::text(frame)).await.unwrap();
            let err = client.next_event().await.unwrap_err();
            assert_eq!(err.http_status(), Some(status));
            assert_eq!(err.retry_after(), retry);
            let ClientError::ApiError { error, .. } = err else {
                panic!("not an API error")
            };
            assert_eq!(error.code.as_deref(), Some(code));
            assert_eq!(error.message, frame);
        }
    }

    #[tokio::test]
    async fn cancelling_a_read_or_losing_the_socket_prevents_reuse() {
        for cancel in [true, false] {
            let (mut client, mut server) = pair(false).await;
            client.create(&Default::default()).await.unwrap();
            server.next().await.unwrap().unwrap();
            if cancel {
                use futures::FutureExt;
                assert!(client.next_event().now_or_never().is_none());
            } else {
                server.close(None).await.unwrap();
                assert!(client.next_event().await.is_err());
            }
            assert!(client.create(&Default::default()).await.is_err());
            assert!(client.next_event().await.is_err());
        }
    }
}
