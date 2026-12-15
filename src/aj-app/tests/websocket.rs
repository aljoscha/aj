//! Exercise real thread ownership, including a background child, at the Codex wire.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use aj_agent::events::AgentId;
use aj_app::host::{AttachRequest, Attachment, Command, HostSetup, SessionHost};
use aj_app::session_setup::RunConfigDefaults;
use aj_app::settings::ConfigLayers;
use aj_app::test_support::{harness_config, snapshot, stored_messages};
use aj_models::auth::AuthStorage;
use aj_models::provider::provider_for;
use aj_models::registry::ModelRegistry;
use aj_models::types::{AssistantContent, CacheRetention, Message, UserContent};
use aj_session::ProjectSessions;
use aj_wire::{ForkPoint, ForkRequest, ForkStart, Frame, PromptInput, ThreadAddress};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
use tokio_tungstenite::{WebSocketStream, accept_hdr_async};

async fn host(dir: &TempDir, listener: &TcpListener) -> SessionHost {
    let mut info = ModelRegistry::load(None)
        .get("openai", "gpt-6.2-sol")
        .unwrap()
        .clone();
    info.api = "openai-codex-responses".into();
    info.base_url = format!("ws://{}", listener.local_addr().unwrap());
    info.reasoning = false;
    info.reasoning_options.clear();
    let mut run = snapshot(Arc::from(provider_for(&info.api).unwrap()));
    run.main.model_key = (info.provider.clone(), info.id.clone());
    run.main.model_info = Arc::new(info);
    // Fixture JWT with the ChatGPT account claim.
    let auth = AuthStorage::for_test(dir.path().join("auth.json"));
    auth.set_runtime_api_key("openai", "e30.eyJodHRwczovL2FwaS5vcGVuYWkuY29tL2F1dGgiOnsiY2hhdGdwdF9hY2NvdW50X2lkIjoiZml4dHVyZSJ9fQ.signature".into()).await;
    run.main.stream_options.cache_retention = CacheRetention::Short;
    run.oracle = run.main.clone();
    let mut config = harness_config(dir);
    config.code_mode = false;
    config.auto_compact = false;
    SessionHost::new(HostSetup {
        config: Arc::new(Mutex::new(config)),
        layers: Arc::new(Mutex::new(ConfigLayers {
            user: Default::default(),
            project: Default::default(),
            project_path: None,
            writes: Default::default(),
        })),
        catalog: Arc::new(vec![]),
        defaults: RunConfigDefaults::fixed(run),
        restore: None,
        persistence: ProjectSessions::new(dir.path().join("sessions")),
        auth,
        working_directory: dir.path().to_owned(),
        name: None,
        idle_grace: None,
        live_capacity: None,
        list_coalesce: None,
    })
    .unwrap()
}

type Socket = WebSocketStream<TcpStream>;

async fn accept(listener: &TcpListener) -> (Socket, String, Value) {
    let mut identity = String::new();
    let mut routing = String::new();
    // Tungstenite's handshake callback returns a full HTTP error response.
    #[allow(clippy::result_large_err)]
    let mut socket = accept_hdr_async(
        listener.accept().await.unwrap().0,
        |request: &Request, response: Response| {
            assert_eq!(request.uri().path(), "/codex/responses");
            identity = request.headers()["x-client-request-id"]
                .to_str()
                .unwrap()
                .to_owned();
            routing = request.headers()["session_id"].to_str().unwrap().to_owned();
            Ok(response)
        },
    )
    .await
    .unwrap();
    let body = request(&mut socket).await;
    assert_eq!(body["prompt_cache_key"], routing);
    assert!(body["previous_response_id"].is_null());
    (socket, identity, body)
}

async fn request(socket: &mut Socket) -> Value {
    let frame = socket.next().await.unwrap().unwrap();
    let body: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
    assert_eq!(body["type"], "response.create");
    body
}

async fn answer(socket: &mut Socket, id: &str, item: Value) {
    let mut added = item.clone();
    added["status"] = json!("in_progress");
    if item["type"] == "message" {
        added["content"] = json!([]);
    } else {
        added["arguments"] = json!("");
    }
    let mut events =
        vec![json!({"type":"response.output_item.added","output_index":0,"item":added})];
    if item["type"] == "message" {
        events.push(json!({
            "type":"response.content_part.added","output_index":0,"item_id":item["id"],
            "content_index":0,"part":{"type":"output_text","text":"","annotations":[]}
        }));
        events.push(json!({
            "type":"response.output_text.delta","output_index":0,"item_id":item["id"],
            "content_index":0,"delta":item["content"][0]["text"]
        }));
    } else {
        events.push(json!({
            "type":"response.function_call_arguments.delta","output_index":0,
            "item_id":item["id"],"delta":item["arguments"]
        }));
    }
    events.push(json!({"type":"response.output_item.done","output_index":0,"item":item}));
    events.push(json!({"type":"response.completed","response":{
        "id":id,"object":"response","created_at":0,"model":"gpt-6.2-sol","output":[item],
        "parallel_tool_calls":true,"tools":[],"status":"completed",
        "usage":{"input_tokens":20,"output_tokens":5,"total_tokens":25}
    }}));
    for (seq, mut event) in events.into_iter().enumerate() {
        event["sequence_number"] = json!(seq);
        socket.send(event.to_string().into()).await.unwrap();
    }
}

fn message(text: &str) -> Value {
    json!({"type":"message","id":format!("msg_{text}"),"role":"assistant",
        "content":[{"type":"output_text","text":text,"annotations":[]}],"status":"completed"})
}

fn prompt(text: &str) -> Command {
    Command::Prompt {
        agent: AgentId::Main,
        content: vec![UserContent::text(text)],
    }
}

async fn until_idle(stream: &mut Attachment) {
    while !matches!(
        stream.recv().await.unwrap(),
        Frame::State { working: false, .. }
    ) {}
}

#[tokio::test]
async fn forks_and_children_have_independent_connections_and_continuations() {
    tokio::time::timeout(Duration::from_secs(20), exercise())
        .await
        .unwrap();
}

async fn exercise() {
    let dir = TempDir::new().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = host(&dir, &listener).await;
    let session = host.create().await.unwrap();
    host.command(&session, prompt("shared-investigation"))
        .await
        .unwrap();
    let (mut a, a_id, first) = accept(&listener).await;
    let handles = host.local_handles(&session).await.unwrap();
    let source = ThreadAddress {
        session: session.clone(),
        thread: handles.journal.id().unwrap(),
    };
    assert_eq!(a_id, format!("{session}:thread:{}", source.thread));
    assert_eq!(first["prompt_cache_key"], a_id);

    // Fork before A answers. Neither waiting for A nor stealing its connection works.
    let at = handles.journal.lock().await.head().unwrap().clone();
    let fork = host
        .fork(
            &source,
            ForkRequest {
                at: ForkPoint::Entry(at),
                changes: Default::default(),
                start: ForkStart::Prompt {
                    input: PromptInput::Text {
                        text: "fork-only-question".into(),
                    },
                },
            },
        )
        .await
        .unwrap()
        .address;
    let (mut b, b_id, branch) = accept(&listener).await;
    assert_eq!(b_id, format!("{session}:thread:{}", fork.thread));
    assert_ne!(b_id, a_id);
    assert_eq!(branch["prompt_cache_key"], b_id);
    assert!(branch["input"].to_string().contains("shared-investigation"));
    assert!(branch["input"].to_string().contains("fork-only-question"));

    let args = json!({"task":"check evidence","fork_turns":"all","run_in_background":true});
    let spawn = json!({
        "type":"function_call","id":"fc_spawn","call_id":"spawn","name":"agent",
        "arguments":args.to_string(),"status":"completed"
    });
    answer(&mut a, "resp_a", spawn).await;
    let ((mut c, c_id, child), parent) = tokio::join!(accept(&listener), request(&mut a));
    assert_eq!(c_id, aj_agent::sub_agent_session_id(&a_id, 1));
    assert_eq!(child["prompt_cache_key"], a_id);
    assert!(child["input"].to_string().contains("shared-investigation"));
    assert!(!child["input"].to_string().contains("fork-only-question"));
    assert_eq!(parent["previous_response_id"], "resp_a");
    assert_eq!(parent["input"].as_array().unwrap().len(), 1);
    assert_eq!(parent["input"][0]["type"], "function_call_output");
    assert_eq!(parent["input"][0]["call_id"], "spawn");

    let attach = |thread| AttachRequest {
        session: session.clone(),
        thread: Some(thread),
        cursor: None,
    };
    let mut source_frames = host.attach(&[attach(source.thread)]).await.unwrap();
    let mut fork_frames = host.attach(&[attach(fork.thread)]).await.unwrap();
    host.thread_command(
        &source,
        Command::Cancel {
            agent: AgentId::Main,
        },
    )
    .await
    .unwrap();
    if let Some(Ok(frame)) = a.next().await {
        assert!(
            frame.is_close(),
            "unexpected frame after cancellation: {frame}"
        );
    }
    until_idle(&mut source_frames).await;

    // C must still be able to commit its own answer after A's cancellation.
    answer(&mut c, "resp_c", message("evidence")).await;
    loop {
        let frame = source_frames.recv().await.unwrap();
        let messages = stored_messages(&[frame]);
        if messages.iter().any(|(agent, msg)| {
            let Some(Message::Assistant(m)) = msg.as_stored_wire() else {
                return false;
            };
            *agent == AgentId::Sub(1)
                && m.content
                    .iter()
                    .any(|block| matches!(block, AssistantContent::Text(t) if t.text == "evidence"))
        }) {
            break;
        }
    }

    answer(&mut b, "resp_b", message("alternative_answer")).await;
    until_idle(&mut fork_frames).await;
    host.thread_command(&fork, prompt("followup"))
        .await
        .unwrap();
    let next = request(&mut b).await;
    assert_eq!(next["previous_response_id"], "resp_b");
    assert_eq!(next["input"].as_array().unwrap().len(), 1);
    assert!(next["input"][0].to_string().contains("followup"));
    answer(&mut b, "resp_b2", message("done")).await;
    until_idle(&mut fork_frames).await;
    host.shutdown().await;
}
