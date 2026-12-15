use super::interruptions::{Inference, command, held, held_over, next, resume};
use super::sub_agents::said;
use super::*;
use aj_agent::message::{
    AgentMessage, AgentMessageKind, TaskNotification, TaskNotificationKind, TaskOutcome,
};

const HIDDEN: &str = "COMMAND_ONLY_HIDDEN_MARKER";
const OUTPUT: &str = "retained notification output";
const PATH: &str = "/fixture/full-output.log";

fn assert_presented(request: &Inference) {
    assert!(request.context.tools.iter().all(|tool| tool.name != "bash"));
    let text = said(request).join("\n");
    assert!(text.contains("Background task #42 finished: echo "));
    assert!(!text.contains(HIDDEN), "full command leaked to inference");
    for retained in ["exit code 0", OUTPUT, PATH] {
        assert!(text.contains(retained), "lost {retained}");
    }
}

#[tokio::test]
async fn runtime_presentation_survives_reopen_resume_and_compaction() {
    let (h, mut requests) = held();
    h.config.lock().unwrap().disabled_tools = vec!["bash".into()];
    let session = h.create().await;
    let mut client = Client::attach(&h.host, &session).await;
    h.prompt(&session, "delegate").await;
    next(&mut requests).await.answer(calling(
        "delegate",
        "delegate-call",
        "agent",
        serde_json::json!({"task":"original child task"}),
    ));
    next(&mut requests)
        .await
        .answer(finalized_text_message("original child report"));
    next(&mut requests)
        .await
        .answer(finalized_text_message("delegation complete"));
    client.pump_until_idle().await;

    // Seed full typed notices, not shell processes or a pre-projected model body.
    let label = format!("echo {}{HIDDEN}\necho second line", "x".repeat(240));
    let body = format!(
        "Background task #42 finished: {label} — exit code 0\n{OUTPUT}\nFull output: {PATH}"
    );
    let notice = TaskNotification::new(
        label.clone(),
        TaskNotificationKind::Bash,
        TaskOutcome::Succeeded,
        body.clone(),
    );
    let handles = h.host.local_handles(&session).await.unwrap();
    let original_child = handles.registry.get(1).expect("original child");
    handles
        .task_registry
        .push_notice(aj_agent::tool::TaskNotice {
            owner: AgentId::Sub(1),
            task_id: 42,
            kind: aj_agent::tool::TaskKind::Bash {
                command: label.clone(),
            },
            label: label.clone(),
            status: TaskStatus::Exited(Some(0)),
            body: body.clone(),
        });
    // This retained child was constructed inside the spawning tool call,
    // through a different builder handoff from the host's resume path.
    resume(&h, &session, 1, "read the notice").await;
    let live_child = next(&mut requests).await;
    assert_eq!(live_child.cache_key, Some(h.child_key(&session, 1)));
    assert_presented(&live_child);
    live_child.answer(finalized_text_message("live child read the notice"));
    client.pump_until_idle().await;
    handles
        .log
        .lock()
        .await
        .append(
            AgentId::Main,
            aj_session::LogEntryKind::Message {
                message: AgentMessage::task_notification(notice.clone()),
            },
        )
        .unwrap();
    drop(handles);
    h.host.shutdown().await;
    let (revived, mut requests) = held_over(&h);
    {
        let mut config = revived.config.lock().unwrap();
        config.disabled_tools = vec!["bash".into()];
        config.compact_keep_recent = 100;
    }
    let handles = revived.host.local_handles(&session).await.unwrap();
    let mut client = Client::attach(&revived.host, &session).await;
    let row = client
        .chat
        .transcript(AgentId::Main)
        .unwrap()
        .entries()
        .iter()
        .find_map(|entry| match &entry.kind {
            aj_app::chat::EntryKind::TaskNotification(row) => Some(row),
            _ => None,
        })
        .expect("ChatState task-notification row");
    assert_eq!(row.label, label);
    assert_eq!(row.body, body);
    assert!(row.body.contains(HIDDEN));

    resume(&revived, &session, 1, "continue child").await;
    let child = next(&mut requests).await;
    assert!(
        !Arc::ptr_eq(&original_child, &handles.registry.get(1).unwrap()),
        "the reopened host must rebuild the child"
    );
    assert_eq!(child.cache_key, Some(revived.child_key(&session, 1)));
    let text = said(&child).join("\n");
    for prior in [
        "original child task",
        "original child report",
        "continue child",
    ] {
        assert!(text.contains(prior), "not a resumed child: missing {prior}");
    }
    assert_presented(&child);
    child.answer(finalized_text_message("child continued"));
    client.pump_until_idle().await;

    revived.prompt(&session, "review notice").await;
    let main = next(&mut requests).await;
    assert_presented(&main);
    main.answer(finalized_text_message(&"old evidence ".repeat(500)));
    client.pump_until_idle().await;
    // A small complete recent turn keeps the cut out of a split turn.
    revived.prompt(&session, "latest").await;
    next(&mut requests)
        .await
        .answer(finalized_text_message("latest answer"));
    client.pump_until_idle().await;
    command(&revived, &session, Command::Compact { instructions: None }).await;
    let summary = next(&mut requests).await;
    assert_eq!(
        summary.context.system_prompt.as_deref(),
        Some(aj_session::compaction::SUMMARIZATION_SYSTEM_PROMPT)
    );
    assert!(summary.context.tools.is_empty());
    assert_presented(&summary);
    summary.answer(finalized_text_message("notification checkpoint"));
    client.pump_until_idle().await;

    let entries = revived.persistence.read_entries(&session).unwrap();
    assert!(entries.iter().any(|entry| matches!(&entry.entry,
        aj_session::LogEntryKind::Compaction { summary, .. } if summary.contains("notification checkpoint"))));
    let notices: Vec<_> = entries
        .iter()
        .filter_map(|entry| match &entry.entry {
            aj_session::LogEntryKind::Message { message } => match &message.kind {
                AgentMessageKind::TaskNotification(notice) => Some(notice),
                _ => None,
            },
            _ => None,
        })
        .collect();
    assert_eq!(notices.len(), 2);
    for stored in notices {
        assert_eq!(stored, &notice);
        assert!(stored.body.contains(HIDDEN));
    }
    revived.host.shutdown().await;
}
