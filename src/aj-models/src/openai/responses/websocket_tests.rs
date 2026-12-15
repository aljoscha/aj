use super::*;
use futures::SinkExt;
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::{WebSocketStream, accept_async};

async fn fixture() -> (TcpListener, ModelInfo, SimpleStreamOptions) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut model = fake_model(false);
    model.base_url = format!("ws://{}/v1", listener.local_addr().unwrap());
    let mut opts = SimpleStreamOptions::default();
    opts.base.api_key = Some("fixture".into());
    (listener, model, opts)
}

async fn read(socket: &mut WebSocketStream<TcpStream>) -> Value {
    let frame = socket.next().await.unwrap().unwrap();
    serde_json::from_str(frame.to_text().unwrap()).unwrap()
}

async fn finish(socket: &mut WebSocketStream<TcpStream>) {
    for frame in partial_text_events("answer") {
        socket.send(frame.into()).await.unwrap();
    }
    socket
        .send(priced_flex_completed_response().to_string().into())
        .await
        .unwrap();
}

#[tokio::test]
async fn continuation_rejection_divergence_and_credential_rotation() {
    let (listener, model, mut opts) = fixture().await;
    let mut session = OpenAiResponsesProvider::default()
        .inference_session()
        .unwrap();
    let mut ctx = Context::new("one");
    ctx.messages.push(Message::User(UserMessage::text("hello")));
    let first = session.stream_simple(&model, &ctx, &opts);
    let mut socket = accept_async(listener.accept().await.unwrap().0)
        .await
        .unwrap();
    let body = read(&mut socket).await;
    assert!(body["previous_response_id"].is_null());
    finish(&mut socket).await;
    ctx.messages.push(Message::Assistant(first.result().await));
    ctx.messages.push(Message::User(UserMessage::text("again")));
    let second = session.stream_simple(&model, &ctx, &opts);
    let delta = read(&mut socket).await;
    assert_eq!(delta["previous_response_id"], "resp_1");
    assert_eq!(delta["input"].as_array().unwrap().len(), 1);
    socket.send(r#"{"type":"error","status":400,"error":{"code":"previous_response_not_found","message":"expired"}}"#.into()).await.unwrap();
    let full = read(&mut socket).await;
    assert!(full["previous_response_id"].is_null());
    assert_eq!(
        full["input"].as_array().unwrap().len(),
        body["input"].as_array().unwrap().len() + 2
    );
    finish(&mut socket).await;
    ctx.messages.push(Message::Assistant(second.result().await));
    ctx.messages.push(Message::User(UserMessage::text("next")));
    ctx.system_prompt = Some("changed".into());
    let third = session.stream_simple(&model, &ctx, &opts);
    assert!(read(&mut socket).await["previous_response_id"].is_null());
    finish(&mut socket).await;
    ctx.messages.push(Message::Assistant(third.result().await));
    ctx.messages.push(Message::User(UserMessage::text("last")));
    opts.base.api_key = Some("new-token".into());
    let fourth = session.stream_simple(&model, &ctx, &opts);
    let mut fresh = accept_async(listener.accept().await.unwrap().0)
        .await
        .unwrap();
    assert!(read(&mut fresh).await["previous_response_id"].is_null());
    for frame in partial_text_events("partial") {
        fresh.send(frame.into()).await.unwrap();
    }
    fresh.close(None).await.unwrap();
    let failed = fourth.result().await;
    assert_eq!(failed.stop_reason, StopReason::Error);
    assert!(!failed.content.is_empty());
    let abandoned = session.stream_simple(&model, &ctx, &opts);
    let mut fresh = accept_async(listener.accept().await.unwrap().0)
        .await
        .unwrap();
    assert!(read(&mut fresh).await["previous_response_id"].is_null());
    drop(abandoned);
    assert!(!matches!(fresh.next().await, Some(Ok(_))));
}

#[tokio::test]
async fn rejected_upgrade_pins_only_this_session_to_sse() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (listener, model, opts) = fixture().await;
    let provider = OpenAiResponsesProvider::default();
    let mut session = provider.inference_session().unwrap();
    let ctx = Context::new("hello");
    let server = tokio::spawn(async move {
        for method in ["GET", "POST", "POST", "GET", "POST"] {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = vec![0; 16384];
            let mut len = 0;
            loop {
                let n = stream.read(&mut buf[len..]).await.unwrap();
                assert_ne!(n, 0);
                len += n;
                let data = String::from_utf8_lossy(&buf[..len]);
                if let Some((headers, body)) = data.split_once("\r\n\r\n") {
                    assert!(headers.starts_with(&format!("{method} /v1/responses ")));
                    let size = headers
                        .lines()
                        .find_map(|s| s.strip_prefix("content-length: "))
                        .unwrap_or("0")
                        .parse::<usize>()
                        .unwrap();
                    if body.len() >= size {
                        break;
                    }
                }
            }
            let response = if method == "GET" {
                "HTTP/1.1 426 Upgrade Required\r\nContent-Length: 0\r\n\r\n".into()
            } else {
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {}\n\n",
                    priced_flex_completed_response()
                )
            };
            stream.write_all(response.as_bytes()).await.unwrap();
        }
    });
    for _ in 0..2 {
        assert_eq!(
            session
                .stream_simple(&model, &ctx, &opts)
                .result()
                .await
                .stop_reason,
            StopReason::Stop
        );
    }
    let mut other = provider.inference_session().unwrap();
    assert_eq!(
        other
            .stream_simple(&model, &ctx, &opts)
            .result()
            .await
            .stop_reason,
        StopReason::Stop
    );
    server.await.unwrap();
}

#[tokio::test]
async fn idle_ping_and_close_reconnect_with_full_context() {
    use tokio_tungstenite::tungstenite::Message as Frame;

    let (listener, model, opts) = fixture().await;
    let mut session = OpenAiResponsesProvider::default()
        .inference_session()
        .unwrap();
    let mut ctx = Context::new("one");
    ctx.messages.push(Message::User(UserMessage::text("hello")));
    let first = session.stream_simple(&model, &ctx, &opts);
    let mut socket = accept_async(listener.accept().await.unwrap().0)
        .await
        .unwrap();
    let body = read(&mut socket).await;
    finish(&mut socket).await;
    ctx.messages.push(Message::Assistant(first.result().await));

    socket.send(Frame::Ping(vec![42].into())).await.unwrap();
    assert_eq!(
        socket.next().await.unwrap().unwrap(),
        Frame::Pong(vec![42].into())
    );
    socket.close(None).await.unwrap();
    // Wait for the peer to drop the connection before starting the next turn.
    assert!(!matches!(socket.next().await, Some(Ok(Frame::Text(_)))));

    ctx.messages.push(Message::User(UserMessage::text("again")));
    let second = session.stream_simple(&model, &ctx, &opts);
    let mut fresh = accept_async(listener.accept().await.unwrap().0)
        .await
        .unwrap();
    let full = read(&mut fresh).await;
    assert!(full["previous_response_id"].is_null());
    assert_eq!(
        full["input"].as_array().unwrap().len(),
        body["input"].as_array().unwrap().len() + 2
    );
    finish(&mut fresh).await;
    assert_eq!(second.result().await.stop_reason, StopReason::Stop);
}
