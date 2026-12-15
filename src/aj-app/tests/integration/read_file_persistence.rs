use std::io::Read;
use std::sync::Arc;

use aj_agent::events::AgentId;
use aj_agent::message::AgentMessage;
use aj_agent::store::SessionStore;
use aj_agent::tool::{ErasedToolDefinition, ToolDetails, ToolOutcome};
use aj_app::export::render_session_html;
use aj_models::types::{Message, ToolResultMessage, UserContent};
use aj_session::{Journal, ProjectSessions, SessionLog};
use aj_tools::ReadFileTool;
use aj_tools::testing::DummyToolContext;
use base64::Engine;
use flate2::read::GzDecoder;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::Mutex;

fn tool_result(id: &str, outcome: &ToolOutcome) -> ToolResultMessage {
    let mut result = ToolResultMessage::text(id, "read_file", "", outcome.is_error);
    result.content = outcome.content.clone();
    result.details = Some(serde_json::to_value(&outcome.details).expect("details serialize"));
    result
}

fn text_body(details: &Value) -> &str {
    details["body"].as_str().expect("text details body")
}

fn persisted_result<'a>(entries: &'a [Value], call_id: &str) -> &'a Value {
    entries
        .iter()
        .find(|entry| entry["message"]["tool_call_id"] == call_id)
        .unwrap_or_else(|| panic!("persisted result {call_id:?}"))
}

fn projected_body<'a>(messages: &'a [AgentMessage], call_id: &str) -> &'a str {
    messages
        .iter()
        .find_map(|message| match message.as_stored_wire() {
            Some(Message::ToolResult(result)) if result.tool_call_id == call_id => {
                result.details.as_ref().map(text_body)
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("projected result {call_id:?}"))
}

fn wire_body<'a>(messages: &'a [Message], call_id: &str) -> &'a str {
    messages
        .iter()
        .find_map(|message| match message {
            Message::ToolResult(result) if result.tool_call_id == call_id => {
                result.details.as_ref().map(text_body)
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("wire result {call_id:?}"))
}

/// The details the cell of `call_id` shows.
fn shown_details<'a>(shown: &'a aj_app::test_support::View, call_id: &str) -> &'a ToolDetails {
    let rows = shown.rows(AgentId::Main).iter();
    let details = rows.filter_map(|row| match &row.kind {
        aj_app::chat::EntryKind::Tool(cell) if cell.call_id == call_id => cell.details.as_ref(),
        _ => None,
    });
    let mut details = details;
    details
        .next()
        .unwrap_or_else(|| panic!("shown result {call_id:?}"))
}

fn shown_body<'a>(shown: &'a aj_app::test_support::View, call_id: &str) -> &'a str {
    match shown_details(shown, call_id) {
        ToolDetails::Text { body, .. } => body,
        other => panic!("text details for {call_id:?}: {other:?}"),
    }
}

fn count_string(value: &Value, target: &str) -> usize {
    match value {
        Value::String(value) => usize::from(value == target),
        Value::Array(values) => values.iter().map(|value| count_string(value, target)).sum(),
        Value::Object(values) => values
            .values()
            .map(|value| count_string(value, target))
            .sum(),
        Value::Null | Value::Bool(_) | Value::Number(_) => 0,
    }
}

fn decoded_export(html: &str) -> Value {
    let payload = html
        .split_once("id=\"session-data\">")
        .and_then(|(_, rest)| rest.split_once("</script>"))
        .map(|(payload, _)| payload)
        .expect("session data island");
    let compressed = base64::engine::general_purpose::STANDARD
        .decode(payload)
        .expect("data island is base64");
    let mut decoded = String::new();
    GzDecoder::new(&compressed[..])
        .read_to_string(&mut decoded)
        .expect("data island gunzips");
    serde_json::from_str(&decoded).expect("export data parses")
}

fn exported_details<'a>(export: &'a Value, call_id: &str) -> &'a Value {
    export["entries"]
        .as_array()
        .expect("export entries")
        .iter()
        .find(|entry| entry["message"]["tool_call_id"] == call_id)
        .map(|entry| &entry["message"]["details"])
        .unwrap_or_else(|| panic!("exported result {call_id:?}"))
}

/// Crosses the real erased producer, persistence subscriber, storage codec,
/// resume projections, replay, print JSON, and HTML export. The second result
/// replaces only the display body at the post-hook boundary, proving that old
/// local-gutter bytes remain inline and are never reinterpreted by readers.
#[tokio::test]
async fn real_read_file_results_compact_and_preserve_post_hook_bodies() {
    const CANONICAL_ID: &str = "canonical-read";
    const HOOKED_ID: &str = "hooked-read";

    let dir = TempDir::new().expect("tempdir");
    let source = (1..=100)
        .map(|line| format!("source line {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(dir.path().join("source.txt"), source).expect("write source");

    let tool: ErasedToolDefinition = ReadFileTool::new().into();
    let mut context = DummyToolContext {
        working_directory: dir.path().to_path_buf(),
        ..DummyToolContext::default()
    };
    let outcome = (tool.func)(
        &mut context,
        json!({"path": "source.txt", "offset": 41, "limit": 40}),
    )
    .await
    .expect("execute read_file");

    let footer = "[20 more lines in file. Use offset=81 to continue.]";
    let absolute_lines = (41..=80)
        .map(|line| format!("{line:>5}: source line {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    let expected_content = format!("{absolute_lines}\n\n{footer}");
    let expected_body = format!("{expected_content}\n");
    let canonical = tool_result(CANONICAL_ID, &outcome);
    let local_lines = (41..=80)
        .enumerate()
        .map(|(index, line)| format!("{:>5}: source line {line}", index + 1))
        .collect::<Vec<_>>()
        .join("\n");
    let legacy_local_body = format!("{local_lines}\n\n{footer}\n");
    let mut hooked = canonical.clone();
    hooked.tool_call_id = HOOKED_ID.to_string();
    hooked.details = Some(json!({
        "kind": "text",
        "summary": "source.txt 41:80",
        "body": legacy_local_body,
    }));

    let persistence = ProjectSessions::new(dir.path().join("sessions"));
    let mut created = SessionLog::create(&persistence).expect("create log");
    created
        .set_system_prompt("test prompt".to_string())
        .expect("set prompt");
    let session_id = created.session_id().to_string();
    let log = Arc::new(Mutex::new(created));
    let journal = Journal::new(Arc::clone(&log));
    for result in [canonical, hooked] {
        journal
            .message(
                AgentId::Main,
                &AgentMessage::wire(Message::ToolResult(result)),
            )
            .await
            .expect("persist tool result");
    }

    let stored = || {
        persistence
            .read_entries(&session_id)
            .expect("read the stored session")
            .iter()
            .map(|entry| serde_json::to_value(entry).expect("record JSON"))
            .collect::<Vec<Value>>()
    };
    let entries = stored();
    let canonical = persisted_result(&entries, CANONICAL_ID);
    let canonical_details = &canonical["message"]["details"];
    assert_eq!(canonical_details["body_ref"]["source"], "content_text");
    assert_eq!(canonical_details["body_ref"]["append_newline"], true);
    assert!(canonical_details.get("body").is_none());
    assert_eq!(count_string(canonical, &expected_content), 1);
    assert!(matches!(
        outcome.content.as_slice(),
        [UserContent::Text(text)] if text.text == expected_content
    ));
    let ToolDetails::Text { summary, body } = &outcome.details else {
        panic!("read_file returned non-text details");
    };
    assert_eq!(summary, "source.txt 41:80");
    assert_eq!(body, &expected_body);

    let hooked = persisted_result(&entries, HOOKED_ID);
    let hooked_details = &hooked["message"]["details"];
    assert_eq!(hooked_details["body"], legacy_local_body);
    assert!(hooked_details.get("body_ref").is_none());

    drop(journal);
    drop(log);
    let resumed = SessionLog::resume(&persistence, &session_id).expect("resume log");
    let head = resumed.latest_leaf(AgentId::Main).expect("user head");
    let branch = resumed.all().linearize(&head, AgentId::Main);
    let projected = branch.agent_messages();
    assert_eq!(projected_body(&projected, CANONICAL_ID), expected_body);
    assert_eq!(projected_body(&projected, HOOKED_ID), legacy_local_body);
    let wire = branch.messages(aj_tools::present_notification);
    assert_eq!(wire_body(&wire, CANONICAL_ID), expected_body);
    assert_eq!(wire_body(&wire, HOOKED_ID), legacy_local_body);
    assert_eq!(
        wire_body(
            &[branch
                .messages(aj_tools::present_notification)
                .pop()
                .expect("last message")],
            HOOKED_ID
        ),
        legacy_local_body,
    );

    let shown = aj_app::test_support::View::attaching(&resumed);
    assert_eq!(shown_body(&shown, CANONICAL_ID), expected_body);
    assert_eq!(shown_body(&shown, HOOKED_ID), legacy_local_body);
    for call in [CANONICAL_ID, HOOKED_ID] {
        let details = serde_json::to_string(shown_details(&shown, call)).unwrap();
        assert!(!details.contains("body_ref"), "{details}");
    }

    let export = decoded_export(&render_session_html(&resumed.all()));
    let exported_canonical = exported_details(&export, CANONICAL_ID);
    assert_eq!(exported_canonical, canonical_details);
    assert_eq!(
        persisted_result(export["entries"].as_array().unwrap(), CANONICAL_ID)["message"]["content"],
        canonical["message"]["content"]
    );
    assert_eq!(
        text_body(exported_details(&export, HOOKED_ID)),
        legacy_local_body,
    );
    assert_eq!(
        stored(),
        entries,
        "resume, replay, and export leave the stored entries unchanged",
    );
}
