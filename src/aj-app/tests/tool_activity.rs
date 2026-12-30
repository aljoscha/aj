//! Nested audit messages cross persistence, remote replay, and the frontend,
//! but never the model-context boundary.

use std::sync::Arc;

use aj_agent::events::{AgentEvent, AgentId, AgentSettings};
use aj_agent::message::{AgentMessage, AgentMessageKind};
use aj_agent::store::AgentStore;
use aj_agent::tool::ToolDetails;
use aj_app::chat::{ChatState, ClientView, EntryKind, ToolStatus};
use aj_app::session::AgentLifecycle;
use aj_models::types::{
    AssistantContent, AssistantMessage, Message, ToolCall, ToolResultMessage, UserMessage,
};
use aj_session::{Journal, ProjectSessions, ThreadLog};
use aj_wire::{DecodedFrame, Frame};
use serde_json::json;
use tokio::sync::Mutex;

#[tokio::test]
async fn tool_activity_persists_replays_and_stays_out_of_model_context() {
    let dir = tempfile::TempDir::new().unwrap();
    let persistence = ProjectSessions::new(dir.path().join("sessions"));
    let log = Arc::new(Mutex::new(ThreadLog::create(&persistence).unwrap()));
    let journal = Journal::new(Arc::clone(&log));
    let body = "nested output, not model input\n".repeat(30);
    let details = ToolDetails::Text {
        summary: "nested read".into(),
        body: body.clone(),
    };
    let mut result = ToolResultMessage::text("nested", "read_file", &body, false);
    result.details = Some(serde_json::to_value(&details).unwrap());
    let call = |id: &str| {
        AgentMessage::tool_activity(
            "cell".into(),
            Message::Assistant(AssistantMessage {
                content: vec![AssistantContent::ToolCall(ToolCall {
                    is_raw: false,
                    id: id.into(),
                    name: "read_file".into(),
                    arguments: json!({"path":"nested.txt"}),
                })],
                ..AssistantMessage::empty()
            }),
        )
    };
    let call_message = call("nested");
    let call_entry = call_message.id().to_string();
    let audit_result =
        AgentMessage::tool_activity("cell".into(), Message::ToolResult(result.clone()));
    // What the agent does: store a message, or announce tool progress.
    // A client that watches is given each as the journal publishes it.
    enum Does {
        Store(AgentMessage),
        Announce(AgentEvent),
    }
    let does = vec![
        Does::Store(AgentMessage::wire(Message::User(UserMessage::text(
            "prompt",
        )))),
        Does::Announce(AgentEvent::ToolExecutionStart {
            agent_id: AgentId::Main,
            call_id: "nested".into(),
            tool: "read_file".into(),
            args: json!({"path":"nested.txt"}),
        }),
        Does::Store(call_message),
        Does::Store(audit_result),
        Does::Announce(AgentEvent::ToolExecutionEnd {
            agent_id: AgentId::Main,
            call_id: "nested".into(),
            tool: "read_file".into(),
            is_error: false,
        }),
        Does::Announce(AgentEvent::ToolExecutionStart {
            agent_id: AgentId::Main,
            call_id: "unfinished".into(),
            tool: "read_file".into(),
            args: json!({"path":"nested.txt"}),
        }),
        Does::Store(call("unfinished")),
    ];
    let settings = AgentSettings {
        context_window: 0,
        provider: "scripted".into(),
        model_id: "scripted".into(),
        thinking: "off".into(),
        thinking_display: "default".into(),
        speed: "standard".into(),
        verbosity: "default".into(),
    };
    let mut stream = journal.stream();
    let mut watching = aj_app::test_support::View::watching([]);
    for step in does {
        match step {
            Does::Store(message) => {
                journal.message(AgentId::Main, &message).await.unwrap();
            }
            Does::Announce(event) => journal.announce(event),
        }
        while let Ok(item) = stream.try_recv() {
            watching.stream(item);
        }
    }
    let live = watching.chat;
    let guard = log.lock().await;
    let stored = persistence.read_entries(guard.session_id()).unwrap();
    let raw = serde_json::to_string(&stored).unwrap();
    assert!(
        raw.contains("body_ref"),
        "fixture must exercise detail hydration"
    );
    let mut resumed = ThreadLog::resume(&persistence, guard.session_id()).unwrap();
    drop(guard);
    for stats in [
        resumed.read_history(AgentId::Main).thread_stats().unwrap(),
        resumed.stats().unwrap(),
    ] {
        // Count both calls, not the result or a synthetic model response.
        assert_eq!(stats.tool_calls, 2);
        assert_eq!(stats.tool_call_counts, [("read_file".into(), 2)]);
        assert_eq!(stats.assistant_messages, 0);
        assert!(stats.usage_breakdown.is_empty());
    }
    let head = resumed.latest_leaf(AgentId::Main).unwrap();
    let thread = resumed.all().linearize(&head, AgentId::Main);
    assert_eq!(thread.agent_messages().len(), 4);
    assert_eq!(thread.messages(aj_tools::present_notification).len(), 1);
    assert!(matches!(
        &thread.messages(aj_tools::present_notification)[0],
        Message::User(_)
    ));
    let model_messages = aj_agent::projection::transcript_to_messages(
        &thread.agent_messages(),
        aj_tools::present_notification,
    );
    assert_eq!(
        serde_json::to_value(model_messages).unwrap(),
        serde_json::to_value(thread.messages(aj_tools::present_notification)).unwrap(),
        "the agent's inference projection of the resume seed excludes audit data"
    );
    for audit in thread.agent_messages().iter().skip(1) {
        assert!(audit.as_stored_wire().is_none());
        assert!(!audit.is_model_input());
    }

    let mut replayed = ChatState::new(settings);
    let mut lifecycle = AgentLifecycle::default();
    let mut audit_count = 0;
    // The session as a client is given it: its entries, over the wire.
    let block = resumed.client_read().block(None).unwrap();
    let frame = Frame::Entries {
        thread: None,
        session: "session".into(),
        epoch: "epoch".into(),
        start: block.start,
        entries: block.entries.sent(),
    };
    let wire = serde_json::to_string(&frame).unwrap();
    let DecodedFrame::Known(decoded) = serde_json::from_str(&wire).unwrap() else {
        panic!("known frame")
    };
    let Frame::Entries {
        start: Some(start),
        entries,
        ..
    } = decoded.value()
    else {
        panic!("an entries frame that starts afresh")
    };
    let entries = aj_app::test_support::entries_of(entries);
    for placed in &entries.entries {
        if let aj_session::LogEntryKind::Message { message } = &placed.entry.entry
            && let AgentMessageKind::ToolActivity(activity) = &message.kind
        {
            audit_count += 1;
            assert_eq!(activity.cell_id, "cell");
            assert_eq!(message.id(), placed.entry.id);
            assert!(!message.is_model_input());
        }
    }
    let mut view = ClientView::new("session".into(), start);
    view.hold(entries).unwrap();
    let _ = view.show(&mut replayed, &mut lifecycle, &Default::default());
    assert_eq!(audit_count, 3);
    let tool_rows = |state: &ChatState| {
        state
            .transcript(AgentId::Main)
            .unwrap()
            .entries()
            .iter()
            .filter_map(|entry| match &entry.kind {
                EntryKind::Tool(tool) => Some((
                    tool.call_id.clone(),
                    tool.args.clone(),
                    tool.status,
                    serde_json::to_value(&tool.details).unwrap(),
                    serde_json::to_value(&tool.content).unwrap(),
                )),
                EntryKind::User(user) => {
                    assert_eq!(user.joined_text(), "prompt");
                    None
                }
                other => panic!("audit created a non-tool row: {other:?}"),
            })
            .collect::<Vec<_>>()
    };
    let rows = tool_rows(&replayed);
    assert_eq!(rows, tool_rows(&live));
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].2, ToolStatus::Done { is_error: false });
    assert_eq!(rows[0].3["body"], body);
    assert_eq!(rows[1].2, ToolStatus::Running);

    resumed
        .append_compaction(
            AgentId::Main,
            "summary".into(),
            call_entry,
            vec![],
            100,
            None,
            None,
            Default::default(),
        )
        .unwrap();
    let resumed = ThreadLog::resume(&persistence, resumed.session_id()).unwrap();
    let head = resumed.latest_leaf(AgentId::Main).unwrap();
    let thread = resumed.all().linearize(&head, AgentId::Main);
    let messages = aj_agent::projection::transcript_to_messages(
        &thread.agent_messages(),
        aj_tools::present_notification,
    );
    assert_eq!(
        messages.len(),
        1,
        "retained audits stay out after compaction and resume"
    );
    assert!(!serde_json::to_string(&messages).unwrap().contains("nested"));
}
