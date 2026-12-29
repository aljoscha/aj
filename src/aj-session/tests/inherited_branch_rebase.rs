use std::sync::Arc;

use aj_agent::events::{AgentId, AgentSettings};
use aj_agent::message::AgentMessage;
use aj_agent::store::{SessionStore, SubAgentStart};
use aj_models::types::{AssistantContent, AssistantMessage, Message, ToolCall, UserMessage};
use aj_session::{Journal, LogEntryKind, LogSnapshot, ProjectSessions, SessionLog};
use tokio::sync::Mutex;

fn user(text: &str) -> LogEntryKind {
    LogEntryKind::Message {
        message: AgentMessage::wire(Message::User(UserMessage::text(text))),
    }
}

fn context(snapshot: &LogSnapshot) -> serde_json::Value {
    serde_json::to_value(
        snapshot
            .model_branch(AgentId::Sub(1))
            .unwrap()
            .agent_messages(),
    )
    .unwrap()
}

fn assert_inherited(snapshot: &LogSnapshot, endpoint: &str) {
    let child = snapshot.agent_branch(AgentId::Sub(1)).unwrap();
    let spawn = child
        .entries()
        .iter()
        .find(|entry| matches!(entry.entry, LogEntryKind::SubAgentSpawn { .. }))
        .unwrap();
    assert_eq!(spawn.parent_id.as_deref(), Some(endpoint));
    assert!(matches!(
        spawn.entry,
        LogEntryKind::SubAgentSpawn {
            inherit_context: true,
            ..
        }
    ));
}

#[tokio::test]
async fn inherited_child_compacts_on_bound_fork_while_main_remains_selected() {
    let root = tempfile::tempdir().unwrap();
    let project = |name: &str| {
        ProjectSessions::for_project(
            root.path().join(name).join("sessions.sqlite3"),
            root.path().join(name),
            name.to_owned(),
        )
    };
    let source = project("source");
    let target = project("target");
    let mut initial = SessionLog::create(&source).unwrap();
    let fork_at = initial
        .append(AgentId::Main, user("shared request"))
        .unwrap()
        .id;
    initial
        .append(AgentId::Main, user("A-only request"))
        .unwrap();
    let session_id = initial.session_id().to_owned();
    let selected_a = initial.current_branch_id().unwrap();
    let log = Arc::new(Mutex::new(initial));
    let a = Journal::new(Arc::clone(&log));
    let branch_b = log
        .lock()
        .await
        .fork_branch(&fork_at, vec![user("B-only retained request")], None)
        .unwrap();
    let b = Journal::new(Arc::new(Mutex::new(
        SessionLog::resume_branch(&source, &session_id, branch_b).unwrap(),
    )));
    let retained = b.lock().await.head().unwrap().clone();
    let response = LogEntryKind::Message {
        message: AgentMessage::wire(Message::Assistant(AssistantMessage {
            content: vec![AssistantContent::ToolCall(ToolCall {
                is_raw: false,
                id: "spawn-child".into(),
                name: "agent".into(),
                arguments: serde_json::json!({}),
            })],
            ..AssistantMessage::empty()
        })),
    };
    let endpoint = b
        .record(|branch| Ok(branch.append(AgentId::Main, response)?.id))
        .await
        .unwrap();
    // The spawn's frozen endpoint is not even B's current tip.
    b.record(|branch| branch.append(AgentId::Main, user("B after spawn response")))
        .await
        .unwrap();
    assert_ne!(b.id(), Some(selected_a));
    assert_eq!(log.lock().await.current_branch_id(), Some(selected_a));
    let started = b
        .sub_agent_start(&SubAgentStart {
            child: 1,
            parent_context: Some(endpoint.clone()),
            task: "child task".into(),
            tool_name: "agent".into(),
            call_id: Some("spawn-child".into()),
            background: true,
            settings: AgentSettings {
                context_window: 0,
                provider: "test".into(),
                model_id: "test".into(),
                thinking: "off".into(),
                thinking_display: String::new(),
                speed: "default".into(),
                verbosity: "default".into(),
            },
        })
        .await
        .unwrap();
    let frozen = serde_json::to_value(started.context).unwrap();
    let frozen_text = frozen.to_string();
    assert!(frozen_text.contains("B-only retained request"));
    assert!(frozen_text.contains("spawn-child"));
    assert!(!frozen_text.contains("A-only request"));
    assert!(!frozen_text.contains("B after spawn response"));
    b.record(|branch| branch.append(AgentId::Main, user("B later request")))
        .await
        .unwrap();
    let snapshot = b.lock().await.branch_read(AgentId::Sub(1)).read().unwrap();
    assert_eq!(context(&snapshot), frozen);
    assert_inherited(&snapshot, &endpoint);
    let tail = b
        .record(|branch| Ok(branch.append(AgentId::Sub(1), user("child tail"))?.id))
        .await
        .unwrap();
    assert_eq!(log.lock().await.current_branch_id(), Some(selected_a));
    b.record(|branch| {
        branch.append_compaction(
            AgentId::Sub(1),
            "child summary".into(),
            tail,
            vec![retained],
            100,
            Some(20),
            None,
            Default::default(),
        )
    })
    .await
    .expect("child compaction must validate against bound B, not selected A");
    let snapshot = b.lock().await.branch_read(AgentId::Sub(1)).read().unwrap();
    let compacted = context(&snapshot);
    let text = compacted.to_string();
    for included in ["child summary", "B-only retained request", "child tail"] {
        assert!(text.contains(included), "missing {included}: {text}");
    }
    for excluded in [
        "A-only request",
        "B after spawn response",
        "B later request",
    ] {
        assert!(!text.contains(excluded), "leaked {excluded}: {text}");
    }
    assert_eq!(log.lock().await.current_branch_id(), Some(selected_a));
    let b_head = b.lock().await.head().cloned();
    drop((a, b, log));

    let snapshot = SessionLog::resume_branch(&source, &session_id, branch_b)
        .unwrap()
        .branch(AgentId::Sub(1))
        .unwrap();
    assert_eq!(context(&snapshot), compacted);
    assert_inherited(&snapshot, &endpoint);
    let exported = source
        .export_jsonl(&session_id, &root.path().join("export"))
        .unwrap();
    assert_eq!(target.import_jsonl(&exported).unwrap(), session_id);
    let imported_b = target
        .branches(&session_id)
        .unwrap()
        .into_iter()
        .find(|branch| branch.head == b_head)
        .unwrap()
        .id;
    let snapshot = SessionLog::resume_branch(&target, &session_id, imported_b)
        .unwrap()
        .branch(AgentId::Sub(1))
        .unwrap();
    assert_eq!(context(&snapshot), compacted);
    assert_inherited(&snapshot, &endpoint);
    let again = target
        .export_jsonl(&session_id, &root.path().join("again"))
        .unwrap();
    assert_eq!(
        std::fs::read(exported).unwrap(),
        std::fs::read(again).unwrap()
    );
}
