//! Cacheable forks and denied operations through real Responses HTTP requests.

use std::sync::Arc;
use std::time::Duration;

use aj_agent::events::AgentId;
use aj_app::session::{SessionCore, SessionEntry, SessionSpec};
use aj_app::session_setup::{ModelConfig, RunConfigSnapshot};
use aj_models::provider::provider_for;
use aj_models::registry::ModelRegistry;
use aj_models::types::{CacheRetention, StreamOptions};
use aj_session::{LogEntryKind, ProjectSessions};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;

fn function(id: &str, name: &str, args: Value) -> Value {
    json!({"type":"function_call", "id":format!("fc_{id}"), "call_id":id,
        "name":name, "arguments":args.to_string(), "status":"completed"})
}

fn exec(id: &str, source: &str) -> Value {
    json!({"type":"custom_tool_call", "id":format!("ctc_{id}"), "call_id":id,
        "name":"exec", "input":format!("// @exec: {{\"yield_time_ms\":600000}}\n{source}"), "status":"completed"})
}

fn text(id: &str, text: &str) -> Value {
    json!({"type":"message", "id":format!("msg_{id}"), "role":"assistant",
        "content":[{"type":"output_text", "text":text,"annotations":[]}], "status":"completed"})
}

fn events(output: &[Value], index: usize) -> String {
    let response = json!({"id":format!("resp_{index}"), "object":"response", "created_at":0,
        "model":"gpt-6.2-sol", "output":output, "parallel_tool_calls":true,
        "tools":[], "status":"completed", "usage":{"input_tokens":20,"output_tokens":5,"total_tokens":25}});
    let mut events = Vec::new();
    for (i, item) in output.iter().enumerate() {
        let mut added = item.clone();
        added["status"] = json!("in_progress");
        match item["type"].as_str().unwrap() {
            "message" => added["content"] = json!([]),
            "function_call" => added["arguments"] = json!(""),
            "custom_tool_call" => added["input"] = json!(""),
            _ => unreachable!(),
        }
        events.push(json!({"type":"response.output_item.added", "output_index":i,"item":added}));
        if item["type"] == "message" {
            events.push(
                json!({"type":"response.content_part.added", "output_index":i, "item_id":item["id"],
                "content_index":0, "part":{"type":"output_text","text":"","annotations":[]}}),
            );
            events.push(
                json!({"type":"response.output_text.delta", "output_index":i, "item_id":item["id"],
                "content_index":0, "delta":item["content"][0]["text"]}),
            );
        } else {
            let (event, field) = if item["type"] == "function_call" {
                ("response.function_call_arguments.delta", "arguments")
            } else {
                ("response.custom_tool_call_input.delta", "input")
            };
            events.push(
                json!({"type":event, "output_index":i, "item_id":item["id"], "delta":item[field]}),
            );
        }
        events.push(json!({"type":"response.output_item.done", "output_index":i,"item":item}));
    }
    events.push(json!({"type":"response.completed", "response":response}));
    events
        .into_iter()
        .enumerate()
        .map(|(seq, mut event)| {
            event["sequence_number"] = json!(seq);
            format!("data: {event}\n\n")
        })
        .collect()
}

async fn request(socket: &mut TcpStream) -> (String, Value) {
    let mut bytes = Vec::new();
    loop {
        assert!(bytes.len() < 4 * 1024 * 1024, "bounded request");
        assert_ne!(socket.read_buf(&mut bytes).await.unwrap(), 0);
        let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let headers = String::from_utf8_lossy(&bytes[..end]).to_string();
        let length: usize = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse().unwrap())
            })
            .unwrap();
        if bytes.len() >= end + 4 + length {
            return (
                headers,
                serde_json::from_slice(&bytes[end + 4..end + 4 + length]).unwrap(),
            );
        }
    }
}

#[tokio::test]
async fn inherited_requests_share_the_prefix_and_routing_but_not_execution_rights() {
    for api in ["openai-responses", "openai-codex-responses"] {
        for code_mode in [false, true] {
            for inherit in [false, true] {
                tokio::time::timeout(Duration::from_secs(20), exercise(api, code_mode, inherit))
                    .await
                    .unwrap();
            }
        }
    }
}

async fn exercise(api: &str, code_mode: bool, inherit: bool) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let fork = if inherit { "all" } else { "none" };
    let spawn = if code_mode {
        exec(
            "spawn",
            &format!(
                "text(await tools.agent({{task: 'Check the evidence.', fork_turns: '{fork}'}}));"
            ),
        )
    } else {
        function(
            "spawn",
            "agent",
            json!({"task":"Check the evidence.", "fork_turns":fork}),
        )
    };
    let mut scripts = vec![vec![text("warm", "Earlier evidence.")], vec![spawn]];
    if inherit {
        let mut denied = if code_mode {
            vec![exec(
                "denied",
                "for (const name of ['agent','oracle']) { try { text(await tools[name]({task:'Do not run.'})); } catch (e) { text(String(e)); } }",
            )]
        } else {
            vec![
                function("delegate", "agent", json!({"task":"Do not run."})),
                function("review", "oracle", json!({"task":"Do not run."})),
            ]
        };
        denied.extend([
            function(
                "goal-create",
                "create_goal",
                json!({"objective":"Do not create."}),
            ),
            function("goal-read", "get_goal", json!({})),
            function("goal-update", "update_goal", json!({"status":"complete"})),
            function(
                "input-wait",
                if code_mode { "yield" } else { "wait" },
                json!({}),
            ),
        ]);
        scripts.push(denied);
    }
    scripts.extend([
        vec![text("child", "Child checked the evidence.")],
        vec![text("parent", "Done.")],
    ]);
    let server = tokio::spawn(async move {
        let mut requests = Vec::new();
        for (index, output) in scripts.into_iter().enumerate() {
            let (mut socket, _) = listener.accept().await.unwrap();
            requests.push(request(&mut socket).await);
            let body = events(&output, index);
            socket.write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
        }
        requests
    });
    // Aborting the test must not leave a socket task behind.
    struct Abort(tokio::task::AbortHandle);
    impl Drop for Abort {
        fn drop(&mut self) {
            self.0.abort();
        }
    }
    let _abort = Abort(server.abort_handle());

    let dir = tempfile::TempDir::new().unwrap();
    let store = ProjectSessions::new(dir.path().join("sessions"));
    let mut info = ModelRegistry::load(None)
        .get("openai", "gpt-6.2-sol")
        .unwrap()
        .clone();
    info.api = api.into();
    info.base_url = url;
    info.reasoning = false;
    info.reasoning_options.clear();
    let model = ModelConfig {
        provider: Arc::from(provider_for(api).unwrap()), model_info: Arc::new(info),
        stream_options: StreamOptions {
            // A non-secret fixture JWT with the account claim required by Codex.
            api_key: Some("e30.eyJodHRwczovL2FwaS5vcGVuYWkuY29tL2F1dGgiOnsiY2hhdGdwdF9hY2NvdW50X2lkIjoiZml4dHVyZSJ9fQ.signature".into()),
            cache_retention: CacheRetention::Short, ..Default::default()
        },
        thinking: None, thinking_display: None, speed: None,
        model_key: ("openai".into(), "gpt-6.2-sol".into()),
    };
    let run = RunConfigSnapshot {
        main: model.clone(),
        oracle: model,
        accounts: Default::default(),
        session_id: None,
        tasks_dir: None,
    };
    let config = aj_conf::Config {
        code_mode,
        auto_compact: false,
        ..Default::default()
    };
    let (core, _) = SessionCore::build(
        &config,
        run,
        &store,
        &SessionSpec::Create {
            entry: SessionEntry::Startup,
            session_env: None,
        },
        None,
    )
    .unwrap();
    core.agent
        .lock()
        .await
        .prompt("Investigate the evidence.".into(), CancellationToken::new())
        .await
        .unwrap();
    core.agent
        .lock()
        .await
        .prompt("Delegate the check.".into(), CancellationToken::new())
        .await
        .unwrap();
    let thread = core.log.lock().await.current_branch_id().unwrap();
    let parent_id = format!("{}:thread:{thread}", core.session_id);
    let child_id = format!("{parent_id}:sub:1");
    let requests = server.await.unwrap();
    let parent = &requests[1].1;
    let child = &requests[2].1;
    assert_eq!(parent["prompt_cache_key"], parent_id);
    assert_eq!(
        child["prompt_cache_key"],
        if inherit {
            parent_id.as_str()
        } else {
            child_id.as_str()
        }
    );
    assert_eq!(child["instructions"], parent["instructions"]);
    assert_eq!(child["model"], parent["model"]);
    if inherit {
        assert_eq!(
            child["tools"], parent["tools"],
            "{api}, Code Mode: {code_mode}"
        );
        let prefix = parent["input"].as_array().unwrap();
        assert!(
            prefix.len() >= 3 && parent["input"].to_string().contains("Earlier evidence."),
            "warm context must precede the spawning response: {}",
            parent["input"]
        );
        assert_eq!(&child["input"].as_array().unwrap()[..prefix.len()], prefix);
        // Codex's preserved-prefix boundary, verbatim (core/src/agent/history.rs).
        let boundary = "You are now a newly spawned child agent. The preceding conversation is inherited parent context. Follow your own role, identity, and task below; earlier identities, tasks, and action-specific approvals belong to your ancestors. Inherited tool calls are historical records; live tool sessions and process handles are not inherited. Report your result to your parent.";
        assert!(child["input"].to_string().contains(boundary));
        let errors = requests[3].1["input"].to_string();
        for name in [
            "agent",
            "oracle",
            "create_goal",
            "get_goal",
            "update_goal",
            if code_mode { "yield" } else { "wait" },
        ] {
            assert!(
                errors.contains(&format!("{name} is not permitted for child agents")),
                "missing denial for {name}: {errors}"
            );
        }
        assert_eq!(requests[3].1["tools"], child["tools"]);
    } else {
        assert_ne!(child["tools"], parent["tools"]);
        assert!(!child["input"].to_string().contains("Earlier evidence"));
    }
    if api == "openai-codex-responses" {
        let headers = &requests[2].0;
        let header = |wanted: &str| {
            headers.lines().find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case(wanted).then_some(value.trim())
            })
        };
        let routing = if inherit {
            parent_id.as_str()
        } else {
            child_id.as_str()
        };
        assert_eq!(header("session_id"), Some(routing));
        assert_eq!(header("x-client-request-id"), Some(child_id.as_str()));
    }
    let log = core.log.lock().await;
    let entries = log.all();
    assert_eq!(
        entries
            .entries_in_order()
            .iter()
            .filter(|entry| matches!(entry.entry, LogEntryKind::SubAgentSpawn { .. }))
            .count(),
        1
    );
    assert!(
        !entries
            .entries_in_order()
            .iter()
            .any(|entry| matches!(entry.entry, LogEntryKind::GoalChange { .. }))
    );
    assert!(
        entries
            .agent_branch(AgentId::Sub(1))
            .unwrap()
            .agent_messages()
            .len()
            < entries
                .model_branch(AgentId::Sub(1))
                .unwrap()
                .agent_messages()
                .len()
            || !inherit
    );
}
