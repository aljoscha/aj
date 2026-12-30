//! Store commits are durable thread state, not transcript or model context.

use std::collections::BTreeMap;
use std::sync::Arc;

use aj_agent::BoxError;
use aj_agent::events::{AgentId, AgentSettings};
use aj_agent::message::AgentMessage;
use aj_agent::store::{AgentStore, SubAgentStart};
use aj_models::types::{Message, UserMessage};
use aj_session::{Journal, ProjectSessions, ThreadLog};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

fn native_run(source: &str) -> aj_app::session_setup::RunConfigSnapshot {
    use aj_app::test_support::{finalized_text_message, scripted_run_config};
    use aj_models::types::{AssistantContent, StopReason, ToolCall};

    let mut call = finalized_text_message("");
    call.stop_reason = StopReason::ToolUse;
    call.content = vec![AssistantContent::ToolCall(ToolCall {
        is_raw: true,
        id: "native-exec".into(),
        name: "exec".into(),
        arguments: json!(source),
    })];
    let run = scripted_run_config(vec![call, finalized_text_message("done")]);
    let mut run = run.lock().unwrap().clone();
    let model = Arc::make_mut(&mut run.main.model_info);
    model.id = "gpt-6-astra".into();
    model.api = "openai-responses".into();
    run.main.model_key = (model.provider.clone(), model.id.clone());
    run
}

async fn prompt(agent: &mut aj_agent::Agent) {
    tokio::time::timeout(
        std::time::Duration::from_secs(20),
        agent.prompt("exercise the store".into(), CancellationToken::new()),
    )
    .await
    .expect("native execution finishes")
    .unwrap();
}

#[tokio::test]
async fn native_error_completion_restores_store_through_session_core_after_compaction() {
    use aj_app::session::{SessionEntry, SessionSpec, ThreadCore};

    let dir = tempfile::TempDir::new().unwrap();
    let persistence = ProjectSessions::new(dir.path().join("sessions"));
    let config = aj_conf::Config {
        code_mode: true,
        ..Default::default()
    };
    let (core, _) = ThreadCore::build(
        &config,
        native_run(r#"store("saved", {count: 42}); throw new Error("original-script-error");"#),
        &persistence,
        &SessionSpec::Create {
            entry: SessionEntry::Startup,
            session_env: None,
        },
        None,
    )
    .unwrap();
    let (mut agent, log, subscription) = core.into_test_agent();
    prompt(&mut agent).await;
    let error = agent
        .messages()
        .iter()
        .find_map(|message| match message.as_stored_wire() {
            Some(Message::ToolResult(result)) if result.tool_name == "exec" => Some(result),
            _ => None,
        })
        .expect("native exec result");
    assert!(error.is_error);
    assert!(
        serde_json::to_string(error)
            .unwrap()
            .contains("original-script-error")
    );
    let mut guard = log.lock().await;
    let session_id = guard.session_id().to_owned();
    let tail = guard.head().unwrap().clone();
    assert_eq!(
        guard
            .all()
            .linearize(&tail, AgentId::Main)
            .code_mode_store(),
        writes(json!({"saved": {"count": 42}}))
    );
    let checkpoint = guard
        .append_compaction(
            AgentId::Main,
            "compacted context".into(),
            tail,
            vec![],
            100,
            None,
            None,
            Default::default(),
        )
        .unwrap();
    let branch = guard.all().linearize(&checkpoint.id, AgentId::Main);
    assert!(branch.entries().len() > branch.agent_messages().len());
    assert!(
        !serde_json::to_string(&branch.agent_messages())
            .unwrap()
            .contains("original-script-error"),
        "the checkpoint must actually remove the storing script from model context"
    );
    agent.reseed_transcript(branch.agent_messages());
    drop(guard);
    agent.reset_code_mode(Default::default()).await.unwrap();
    drop(agent);
    drop(subscription);
    drop(log);

    let (core, _) = ThreadCore::build(
        &config,
        native_run(r#"text("restored-count=" + load("saved").count);"#),
        &persistence,
        &SessionSpec::Resume {
            entry: SessionEntry::Startup,
            session_id,
        },
        None,
    )
    .unwrap();
    let (mut agent, _log, _subscription) = core.into_test_agent();
    prompt(&mut agent).await;
    let result = agent
        .messages()
        .iter()
        .rev()
        .find_map(|message| match message.as_stored_wire() {
            Some(Message::ToolResult(result)) if result.tool_name == "exec" => Some(result),
            _ => None,
        })
        .unwrap();
    assert!(!result.is_error);
    assert!(
        serde_json::to_string(result)
            .unwrap()
            .contains("restored-count=42")
    );
    agent.reset_code_mode(Default::default()).await.unwrap();
}

#[tokio::test]
async fn native_cancelled_cell_leaves_no_store_commit_on_reopen() {
    use aj_agent::tool::{TaskKind, TaskStatus};
    use aj_app::session::{SessionEntry, SessionSpec, ThreadCore};

    let dir = tempfile::TempDir::new().unwrap();
    let persistence = ProjectSessions::new(dir.path().join("sessions"));
    let config = aj_conf::Config {
        code_mode: true,
        ..Default::default()
    };
    let (core, _) = ThreadCore::build(
        &config,
        native_run(r#"store("cancelled", 42); yield_control(); await new Promise(() => {});"#),
        &persistence,
        &SessionSpec::Create {
            entry: SessionEntry::Startup,
            session_env: None,
        },
        None,
    )
    .unwrap();
    let tasks = core.task_registry.clone();
    let (mut agent, log, subscription) = core.into_test_agent();
    prompt(&mut agent).await;
    let running = tasks.snapshot();
    assert_eq!(running.len(), 1, "the cell yielded after staging a write");
    assert!(matches!(running[0].kind, TaskKind::CodeMode { .. }));
    assert_eq!(running[0].status, TaskStatus::Running);
    tasks.shutdown();
    tokio::time::timeout(
        std::time::Duration::from_secs(20),
        tasks.wait_terminal(running[0].id),
    )
    .await
    .expect("the cancelled cell ends");
    agent.reset_code_mode(Default::default()).await.unwrap();
    let session_id = log.lock().await.session_id().to_owned();
    drop(agent);
    drop(subscription);
    drop(log);
    let resumed = ThreadLog::resume(&persistence, &session_id).unwrap();
    assert!(
        resumed
            .all()
            .linearize(resumed.head().unwrap(), AgentId::Main)
            .code_mode_store()
            .is_empty()
    );
    let block = resumed.client_read().block(None).expect("read the block");
    assert!(!block.entries.entries.iter().any(|placed| matches!(
        placed.entry.entry,
        aj_session::LogEntryKind::CodeModeStore { .. }
    )));
}

#[tokio::test]
async fn completed_uncollected_cell_flushes_its_store_before_session_shutdown() {
    use aj_agent::tool::{TaskKind, TaskStatus};
    use aj_app::session::{SessionEntry, SessionSpec, ThreadCore};

    let dir = tempfile::TempDir::new().unwrap();
    let persistence = ProjectSessions::new(dir.path().join("sessions"));
    let (core, _) = ThreadCore::build(
        &aj_conf::Config {
            code_mode: true,
            ..Default::default()
        },
        native_run(r#"store("uncollected", 42); yield_control();"#),
        &persistence,
        &SessionSpec::Create {
            entry: SessionEntry::Startup,
            session_env: None,
        },
        None,
    )
    .unwrap();
    let tasks = core.task_registry.clone();
    let (mut agent, log, journal) = core.into_test_agent();
    let mut stream = journal.stream();
    prompt(&mut agent).await;
    // The cell's write is stored, and published as its entry.
    let committed = async {
        loop {
            let item = stream.recv().await.expect("the journal streams");
            let aj_session::Committed::Entries(entries, _) = item else {
                continue;
            };
            let mut entries = entries.entries.iter();
            if entries.any(|placed| {
                matches!(
                    placed.entry.entry,
                    aj_session::LogEntryKind::CodeModeStore { .. }
                )
            }) {
                break;
            }
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(20), committed)
        .await
        .expect("cell commits without wait");
    let open = tasks.snapshot();
    assert_eq!(open.len(), 1);
    assert!(matches!(open[0].kind, TaskKind::CodeMode { .. }));
    assert_eq!(
        open[0].status,
        TaskStatus::Running,
        "result is still uncollected"
    );
    let guard = log.lock().await;
    let reopened = ThreadLog::resume(&persistence, guard.session_id()).unwrap();
    assert_eq!(
        reopened
            .all()
            .linearize(reopened.head().unwrap(), AgentId::Main)
            .code_mode_store(),
        writes(json!({"uncollected": 42}))
    );
    drop(guard);
    tasks.shutdown();
    tokio::time::timeout(
        std::time::Duration::from_secs(20),
        tasks.wait_terminal(open[0].id),
    )
    .await
    .expect("shutdown ends the uncollected cell");
    agent.reset_code_mode(Default::default()).await.unwrap();
}

fn writes(value: Value) -> BTreeMap<String, Value> {
    serde_json::from_value(value).unwrap()
}

/// Store one Code Mode execution's writes on `agent_id`'s thread.
async fn commit(journal: &Journal, agent_id: AgentId, value: Value) -> Result<u64, BoxError> {
    journal.code_mode_store(agent_id, &writes(value)).await
}

fn settings() -> AgentSettings {
    AgentSettings {
        context_window: 0,
        provider: "scripted".into(),
        model_id: "scripted".into(),
        thinking: "off".into(),
        thinking_display: "default".into(),
        speed: "standard".into(),
        verbosity: "default".into(),
    }
}

#[tokio::test]
async fn code_mode_store_flushes_without_messages_and_replays_without_chat_or_usage() {
    let dir = tempfile::TempDir::new().unwrap();
    let persistence = ProjectSessions::new(dir.path().join("sessions"));
    let log = Arc::new(Mutex::new(ThreadLog::create(&persistence).unwrap()));
    let journal = Journal::new(Arc::clone(&log));
    let mut rx = journal.stream();
    let stored = writes(json!({"secret": {"nested": [1, null, true]}}));
    commit(
        &journal,
        AgentId::Main,
        json!({"secret": {"nested": [1, null, true]}}),
    )
    .await
    .unwrap();
    // The write is published as its entry. A client derives nothing to
    // show from it.
    let mut published = Vec::new();
    while let Ok(item) = rx.try_recv() {
        published.push(item);
    }
    let Some(aj_session::Committed::Entries(entries, _)) = published.last() else {
        panic!("the store write is published as entries");
    };
    let forwarded = entries.entries.last().expect("the write's entry");
    assert!(matches!(
        &forwarded.entry.entry,
        aj_session::LogEntryKind::CodeModeStore { writes } if *writes == stored
    ));
    let identity = forwarded.entry.id.clone();
    let shown = aj_app::test_support::View::watching(published);
    assert!(shown.rows(AgentId::Main).is_empty());
    let guard = log.lock().await;
    // No explicit flush or following tool result can make this test pass.
    let resumed = ThreadLog::resume(&persistence, guard.session_id()).unwrap();
    let branch = resumed
        .all()
        .linearize(resumed.head().unwrap(), AgentId::Main);
    assert!(branch.agent_messages().is_empty());
    assert!(branch.messages(aj_tools::present_notification).is_empty());
    assert_eq!(
        branch.code_mode_store(),
        writes(json!({"secret": {"nested": [1, null, true]}}))
    );
    // A client that attaches is given the same entry, and it shows
    // nothing: no chat row and no usage.
    let block = resumed.client_read().block(None).expect("read the block");
    let given: Vec<_> = block
        .entries
        .entries
        .iter()
        .filter(|placed| {
            matches!(
                placed.entry.entry,
                aj_session::LogEntryKind::CodeModeStore { .. }
            )
        })
        .map(|placed| placed.entry.id.clone())
        .collect();
    assert_eq!(given, [identity]);
    let shown = aj_app::test_support::View::attaching(&resumed);
    assert!(
        shown.rows(AgentId::Main).is_empty(),
        "state must show no chat or usage row"
    );
}

#[tokio::test]
async fn code_mode_store_follows_branch_and_thread_ancestry_across_compaction() {
    let dir = tempfile::TempDir::new().unwrap();
    let persistence = ProjectSessions::new(dir.path().join("sessions"));
    let log = Arc::new(Mutex::new(ThreadLog::create(&persistence).unwrap()));
    let journal = Journal::new(Arc::clone(&log));
    commit(
        &journal,
        AgentId::Main,
        json!({"common": 1, "value": "base"}),
    )
    .await
    .unwrap();
    let fork = log.lock().await.head().unwrap().clone();
    commit(&journal, AgentId::Sub(1), json!({"orphan": true}))
        .await
        .expect_err("unspawned child cannot write");
    journal
        .sub_agent_start(&SubAgentStart {
            parent_context: None,
            child: 1,
            task: "child".into(),
            tool_name: "agent".into(),
            call_id: None,
            background: false,
            settings: settings(),
        })
        .await
        .unwrap();
    commit(&journal, AgentId::Sub(1), json!({"value": "child"}))
        .await
        .unwrap();
    assert_eq!(log.lock().await.head(), Some(&fork));
    commit(
        &journal,
        AgentId::Main,
        json!({"value": "abandoned", "sibling_only": true}),
    )
    .await
    .unwrap();
    let sibling = log.lock().await.head().unwrap().clone();
    let branch = log
        .lock()
        .await
        .fork(
            &fork,
            vec![aj_session::LogEntryKind::Message {
                message: AgentMessage::wire(Message::User(UserMessage::text("retained prompt"))),
            }],
            None,
        )
        .unwrap();
    let session = log.lock().await.session_id().to_owned();
    let fork_log = ThreadLog::open_thread(&persistence, &session, branch).unwrap();
    let branch = Journal::new(Arc::new(Mutex::new(fork_log)));
    let tail = branch.lock().await.head().unwrap().clone();
    branch
        .record(|log| {
            log.append_compaction(
                AgentId::Main,
                "summary".into(),
                tail,
                vec![],
                100,
                None,
                None,
                Default::default(),
            )
        })
        .await
        .unwrap();
    commit(&branch, AgentId::Main, json!({"value": null}))
        .await
        .unwrap();
    let guard = log.lock().await;
    // Reopen the explicit owner, independently of the session's default Main.
    let resumed =
        ThreadLog::open_thread(&persistence, guard.session_id(), branch.id().unwrap()).unwrap();
    let read = resumed.history(AgentId::Main).unwrap();
    let current = read.agent_history(AgentId::Main).expect("a branch");
    assert_eq!(
        current.agent_messages().len(),
        2,
        "summary plus retained prompt"
    );
    assert_eq!(
        current.code_mode_store(),
        writes(json!({"common": 1, "value": null}))
    );
    assert!(resumed.history_at(&sibling).unwrap().is_none());
    let original = ThreadLog::resume(&persistence, guard.session_id()).unwrap();
    let store_at = |entry: &String| {
        let read = original.history_at(entry).unwrap();
        let read = read.expect("a stored entry").read().unwrap();
        read.linearize(entry, AgentId::Main).code_mode_store()
    };
    assert_eq!(
        store_at(&sibling),
        writes(json!({"common": 1, "value": "abandoned", "sibling_only": true}))
    );
    assert_eq!(
        store_at(&fork),
        writes(json!({"common": 1, "value": "base"}))
    );
    let child = AgentId::Sub(1);
    assert!(
        resumed
            .history(child)
            .unwrap()
            .agent_history(child)
            .is_none(),
        "the child spawned after the fork point"
    );
    let run = original.history(child).unwrap().agent_history(child);
    assert_eq!(
        run.expect("a run").code_mode_store(),
        writes(json!({"value": "child"}))
    );
}
