//! Self-contained HTML export of a session.
//!
//! [`render_session_html`] assembles a single static HTML document that
//! renders the session entirely client-side. The exporter ships the
//! whole session as JSON plus a vendored renderer: it does not render
//! the transcript server-side. The browser parses the embedded entries
//! and builds the view (messages, tool results, sub-agent runs,
//! markdown, syntax highlighting), so the same file is both a readable
//! transcript and the source data used by the page.
//!
//! What gets embedded:
//! - the directory of stored Main threads, with their tags, archive state,
//!   fork points and heads, and a client-selected initial thread,
//! - the on-disk entries (`LogEntry`), with session environment
//!   values redacted, assistant replay signatures omitted, valid diff
//!   details normalized, and repeated text bodies stored as references,
//! - the page renderer (`template.js`),
//! - `marked` (markdown), vendored under `assets/export/vendor` (see its
//!   `PROVENANCE.md`).
//!
//! Security: the session rides in a `<script type="application/octet-stream">`
//! block as gzip-compressed, base64-encoded bytes. The base64 alphabet
//! has no `<`, so the payload cannot open or close a tag and needs no
//! further escaping. The browser inflates it with the native
//! `DecompressionStream` and `JSON.parse`s the result. The renderer treats raw
//! HTML in prose as inert text and restricts link/image URLs to a scheme
//! allow-list, so a shared transcript cannot inject markup or scripts.

use std::io::Write;

use aj_agent::message::AgentMessageKind;
use aj_models::types::{AssistantContent, Message, UserContent};
use aj_session::{
    EntryId, LogEntry, LogEntryKind, LogSnapshot, compact_tool_details, resolve_tool_details,
};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use flate2::Compression;
use flate2::write::GzEncoder;
use serde::{Serialize, Serializer};

/// The HTML shell with `{{KEY}}` placeholders, filled by
/// [`fill_template`].
const TEMPLATE: &str = include_str!("../assets/export/template.html");
const CSS: &str = include_str!("../assets/export/template.css");
const APP_JS: &str = include_str!("../assets/export/template.js");
const MARKED_JS: &str = include_str!("../assets/export/vendor/marked.min.js");
const REDACTED_ENV_VALUE: &str = "[redacted]";

/// Full license text for the vendored library, embedded in the export so
/// every shared copy carries the notice the MIT license requires to
/// travel with a redistribution.
const MARKED_LICENSE: &str = include_str!("../assets/export/vendor/marked.LICENSE");

/// The embedded session envelope. Its entries are for reading, not replay.
#[derive(Serialize)]
struct ExportData<'a> {
    session_id: &'a str,
    threads: Vec<ExportThread<'a>>,
    selected_thread: String,
    leaf_id: Option<&'a EntryId>,
    entries: Vec<ExportEntry<'a>>,
}

/// Thread UUIDs travel as canonical strings.
#[derive(Serialize)]
struct ExportThread<'a> {
    id: String,
    tag: Option<&'a str>,
    archived: bool,
    parent_id: Option<String>,
    fork_entry_id: Option<&'a EntryId>,
    head_id: Option<&'a EntryId>,
}

struct ExportEntry<'a>(&'a LogEntry);

impl Serialize for ExportEntry<'_> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let entry = self.0;
        if matches!(entry.entry, LogEntryKind::EnvChange { .. }) {
            let mut redacted = entry.clone();
            let LogEntryKind::EnvChange { env } = &mut redacted.entry else {
                unreachable!("entry kind was checked above");
            };
            for value in env.values_mut() {
                *value = REDACTED_ENV_VALUE.to_string();
            }
            return redacted.serialize(serializer);
        }
        let LogEntryKind::Message { message } = &entry.entry else {
            return entry.serialize(serializer);
        };
        let wire = match &message.kind {
            AgentMessageKind::Wire(wire) => wire,
            AgentMessageKind::ToolActivity(activity) => &activity.message,
            _ => return entry.serialize(serializer),
        };
        // Most entries already have their export shape. Only copy a changed
        // entry, and keep the original message wrapper and framing intact.
        let details = match wire {
            Message::Assistant(assistant) => {
                if !assistant.content.iter().any(|block| match block {
                    AssistantContent::Thinking(t) => t.thinking_signature.is_some(),
                    AssistantContent::Text(t) => t.text_signature.is_some(),
                    AssistantContent::ToolCall(_) => false,
                }) {
                    return entry.serialize(serializer);
                }
                None
            }
            Message::ToolResult(result) => {
                let Some(raw) = &result.details else {
                    return entry.serialize(serializer);
                };
                let replacement = match raw.get("kind").and_then(serde_json::Value::as_str) {
                    Some("diff") => resolve_tool_details(raw, &result.content)
                        .map(serde_json::to_value)
                        .transpose()
                        .map_err(serde::ser::Error::custom)?,
                    Some("text") => compact_tool_details(raw, &result.content),
                    _ => None,
                };
                if replacement.is_none() {
                    return entry.serialize(serializer);
                }
                replacement
            }
            Message::User(_) => return entry.serialize(serializer),
        };
        let mut normalized = entry.clone();
        let LogEntryKind::Message { message } = &mut normalized.entry else {
            unreachable!()
        };
        let wire = match &mut message.kind {
            AgentMessageKind::Wire(wire) => wire,
            AgentMessageKind::ToolActivity(activity) => &mut activity.message,
            _ => unreachable!(),
        };
        match wire {
            Message::Assistant(assistant) => {
                for block in &mut assistant.content {
                    match block {
                        AssistantContent::Thinking(t) => t.thinking_signature = None,
                        AssistantContent::Text(t) => t.text_signature = None,
                        AssistantContent::ToolCall(_) => {}
                    }
                }
            }
            Message::ToolResult(result) => result.details = details,
            Message::User(_) => unreachable!(),
        }
        normalized.serialize(serializer)
    }
}

fn export_data(log: &LogSnapshot, focus: Option<aj_session::ThreadId>) -> ExportData<'_> {
    let branches = log.branches();
    let selected = focus
        .and_then(|id| branches.iter().find(|branch| branch.id == id))
        .or_else(|| {
            branches
                .iter()
                .find(|branch| branch.head_id.as_ref() == log.head())
        })
        .or_else(|| branches.first());
    let mut threads: Vec<_> = branches
        .iter()
        .map(|branch| ExportThread {
            id: branch.id.to_string(),
            tag: branch.tag.as_deref(),
            archived: branch.archived,
            parent_id: branch.parent_id.map(|id| id.to_string()),
            fork_entry_id: branch.fork_entry_id.as_ref(),
            head_id: branch.head_id.as_ref(),
        })
        .collect();
    // A session draft has no stored ID. Keep its transcript navigable
    // without minting a durable address.
    if threads.is_empty() {
        threads.push(ExportThread {
            id: "draft".into(),
            tag: None,
            archived: false,
            parent_id: None,
            fork_entry_id: None,
            head_id: log.head(),
        });
    }
    ExportData {
        session_id: log.session_id(),
        selected_thread: selected.map_or_else(|| "draft".into(), |branch| branch.id.to_string()),
        leaf_id: selected.map_or_else(|| log.head(), |branch| branch.head_id.as_ref()),
        threads,
        entries: log
            .entries_in_order()
            .into_iter()
            .map(ExportEntry)
            .collect(),
    }
}

/// Render a whole session to a self-contained HTML document.
///
/// `log` is a read of the whole session (see
/// [`aj_session::SessionLog::whole`]), so rendering holds no lock and is
/// safe while a turn is in flight.
pub fn render_session_html(log: &LogSnapshot) -> String {
    render_session_html_at(log, None)
}

/// As [`render_session_html`], initially showing the requested Main thread
/// if it still exists. Focus affects presentation, not what is exported.
pub fn render_session_html_at(log: &LogSnapshot, focus: Option<aj_session::ThreadId>) -> String {
    let title = derive_title(log)
        .map(|t| truncate_title(&t))
        .unwrap_or_else(|| "aj session".to_string());

    let data = export_data(log, focus);
    let session_data = embed_session(&data);
    let licenses = format!("marked (MIT) https://github.com/markedjs/marked\n\n{MARKED_LICENSE}");

    // The untrusted values (title, session JSON) are filled in the same
    // single pass as the trusted assets, and `fill_template` never
    // re-scans what it inserts, so a prompt that contains a literal
    // `{{...}}` cannot be reinterpreted as a placeholder.
    fill_template(
        TEMPLATE,
        &[
            ("TITLE", &escape(&title)),
            ("CSS", CSS),
            ("MARKED_JS", MARKED_JS),
            ("APP_JS", APP_JS),
            ("LICENSES", &licenses),
            ("SESSION_DATA", &session_data),
        ],
    )
}

/// Replace `{{KEY}}` placeholders in one left-to-right pass.
///
/// Inserted values are never re-scanned, so untrusted content cannot
/// introduce new placeholders. An unknown `{{...}}` is emitted verbatim
/// rather than dropped, which surfaces a typo'd placeholder instead of
/// silently blanking it.
fn fill_template(template: &str, vars: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len() + 16 * 1024);
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        match after.find("}}") {
            Some(end) => {
                let key = &after[..end];
                match vars.iter().find(|(k, _)| *k == key) {
                    Some((_, value)) => out.push_str(value),
                    None => {
                        out.push_str("{{");
                        out.push_str(key);
                        out.push_str("}}");
                    }
                }
                rest = &after[end + 2..];
            }
            None => {
                out.push_str("{{");
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Serialize the export envelope, gzip-compress it, and base64-encode
/// the result for embedding in a `<script>` element.
///
/// Compression keeps large text tool results and long sessions compact. The
/// base64 alphabet contains no `<`, so the payload is inert inside its
/// surrounding element without any further escaping. The browser reverses
/// both steps with `DecompressionStream` and `JSON.parse`.
fn embed_session(data: &ExportData) -> String {
    let json = serde_json::to_vec(data).expect("ExportData always serializes");
    let mut encoder = GzEncoder::new(Vec::new(), Compression::best());
    // Gzipping to an in-memory buffer is infallible, so a failure here is
    // a bug rather than something to paper over with empty output (which
    // would inflate to "" and leave the page unable to parse its data).
    let gzipped = encoder
        .write_all(&json)
        .and_then(|()| encoder.finish())
        .expect("gzip to a Vec cannot fail");
    BASE64.encode(gzipped)
}

/// The first user prompt's text on the selected branch, used for the page
/// `<title>`, which the renderer also shows as the heading.
fn derive_title(log: &LogSnapshot) -> Option<String> {
    log.shown(1, u64::MAX).find_map(|(_, entry)| {
        let LogEntryKind::Message { message } = &entry.entry else {
            return None;
        };
        match message.as_stored_wire() {
            Some(Message::User(user)) => first_text(&user.content),
            _ => None,
        }
    })
}

/// The first non-empty text block of a message.
fn first_text(content: &[UserContent]) -> Option<String> {
    content.iter().find_map(|c| match c {
        UserContent::Text(t) if !t.text.trim().is_empty() => Some(t.text.clone()),
        _ => None,
    })
}

/// Collapse a prompt to a single-line title, capped at 80 characters.
fn truncate_title(text: &str) -> String {
    let line = text.split('\n').next().unwrap_or(text).trim();
    if line.chars().count() > 80 {
        let truncated: String = line.chars().take(80).collect();
        format!("{truncated}\u{2026}")
    } else {
        line.to_string()
    }
}

/// Escape the five characters that are unsafe in HTML text or
/// double-quoted attribute values.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Read;

    use aj_agent::events::AgentId;
    use aj_session::{ProjectSessions, SessionLog};
    use flate2::read::GzDecoder;
    use tempfile::tempdir;

    use super::*;

    /// Open a log from a JSONL fixture written into a temp sessions
    /// directory, exercising the same `resume` path the binary uses.
    fn log_from_jsonl(lines: &[&str]) -> (tempfile::TempDir, SessionLog) {
        let dir = tempdir().expect("tempdir");
        let id = "test-session";
        fs::write(dir.path().join(format!("{id}.jsonl")), lines.join("\n")).expect("write fixture");
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let (_, imported) = persistence
            .migrate_jsonl_with_id(id)
            .expect("import fixture");
        let id = imported.expect("fresh fixture has a migrated session ID");
        let log = SessionLog::resume(&persistence, &id).expect("resume fixture");
        (dir, log)
    }

    /// The raw (base64) payload from the embedded data island.
    fn data_island(html: &str) -> &str {
        html.split_once("id=\"session-data\">")
            .and_then(|(_, rest)| rest.split_once("</script>"))
            .map(|(payload, _)| payload)
            .expect("data island present")
    }

    /// Decode the data island back to its JSON text (reverse of
    /// [`embed_session`]: base64-decode then gunzip), so tests can assert
    /// on the embedded session content.
    fn decoded_island(html: &str) -> String {
        let gzipped = BASE64.decode(data_island(html)).expect("island is base64");
        let mut json = String::new();
        GzDecoder::new(&gzipped[..])
            .read_to_string(&mut json)
            .expect("island gunzips to utf-8");
        json
    }

    const SYSTEM: &str = r#"{"id":"root0001","timestamp":"2024-01-01T00:00:00Z","thread":"meta","type":"system_prompt","text":"You are aj."}"#;
    const USER: &str = r#"{"id":"u0000001","parent_id":"root0001","timestamp":"2024-01-01T00:00:01Z","thread":"user","type":"message","message":{"role":"user","content":[{"type":"text","text":"Hello **world**"}],"timestamp":1704067201000}}"#;
    const ASSISTANT: &str = r#"{"id":"a0000001","parent_id":"u0000001","timestamp":"2024-01-01T00:00:02Z","thread":"user","type":"message","message":{"role":"assistant","content":[{"type":"text","text":"Reading the file."},{"type":"tool_call","id":"call-1","name":"read_file","arguments":{"path":"/tmp/x"}}],"api":"anthropic-messages","provider":"anthropic","model":"claude-test","usage":{"input":10,"output":5,"cache_read":0,"cache_write":0,"total_tokens":15,"cost":{"input":0.0,"output":0.0,"cache_read":0.0,"cache_write":0.0,"total":0.0}},"stop_reason":"ToolUse","timestamp":1704067202000}}"#;
    const TOOL_RESULT: &str = r#"{"id":"t0000001","parent_id":"a0000001","timestamp":"2024-01-01T00:00:03Z","thread":"user","type":"message","message":{"role":"tool_result","tool_call_id":"call-1","tool_name":"read_file","content":[{"type":"text","text":"the file body"}],"details":{"kind":"text","summary":"read_file /tmp/x","body":"the file body"},"is_error":false,"timestamp":1704067203000}}"#;
    // A task-task notification on the main thread, in the new on-disk
    // shape (`role:"task_notification"` with structured fields).
    const NOTIFICATION_ROOT: &str = r#"{"id":"n0000001","parent_id":"root0001","timestamp":"2024-01-01T00:00:01Z","thread":"user","type":"message","message":{"role":"task_notification","label":"cargo build","kind":"bash","outcome":{"status":"succeeded"},"body":"exit code 0"}}"#;
    const USER_AFTER_NOTICE: &str = r#"{"id":"u0000009","parent_id":"n0000001","timestamp":"2024-01-01T00:00:02Z","thread":"user","type":"message","message":{"role":"user","content":[{"type":"text","text":"typed after notice"}],"timestamp":1704067202000}}"#;
    const NOTIFICATION_TAIL: &str = r#"{"id":"n0000002","parent_id":"t0000001","timestamp":"2024-01-01T00:00:04Z","thread":"user","type":"message","message":{"role":"task_notification","label":"cargo build","kind":"bash","outcome":{"status":"succeeded"},"body":"exit code 0"}}"#;

    #[test]
    fn escapes_html_special_chars() {
        assert_eq!(escape("a<b>&\"'"), "a&lt;b&gt;&amp;&quot;&#39;");
    }

    #[test]
    fn fill_template_is_single_pass() {
        // A value that itself looks like a placeholder must be inserted
        // verbatim, not expanded by a later key.
        let out = fill_template("[{{A}}][{{B}}]", &[("A", "{{B}}"), ("B", "x")]);
        assert_eq!(out, "[{{B}}][x]");
        // Unknown placeholders survive so a typo is visible.
        assert_eq!(fill_template("{{NOPE}}", &[]), "{{NOPE}}");
    }

    #[test]
    fn assembles_self_contained_document() {
        let (_dir, log) = log_from_jsonl(&[SYSTEM, USER, ASSISTANT, TOOL_RESULT]);
        let html = render_session_html(&log.all());

        assert!(html.starts_with("<!DOCTYPE html>"));
        // Every placeholder is filled.
        assert!(!html.contains("{{"), "unfilled placeholder remains");
        // Renderer and vendored library are inlined.
        assert!(html.contains("marked"), "marked not embedded");
        assert!(html.contains("id=\"session-data\""), "data island missing");
        // No external assets are referenced.
        assert!(!html.contains("src=\"http"), "external script referenced");
    }

    #[test]
    fn assembles_independent_sidebar_filters() {
        let (_dir, log) = log_from_jsonl(&[SYSTEM, USER, ASSISTANT, TOOL_RESULT]);
        let html = render_session_html(&log.all());

        assert!(html.contains("id=\"filter-default\""));
        for category in ["user", "assistant", "tools", "subagents", "state"] {
            assert!(
                html.contains(&format!("data-entry-filter=\"{category}\"")),
                "missing {category} sidebar toggle"
            );
        }
        assert_eq!(html.matches("data-entry-filter=").count(), 5);
    }

    #[test]
    fn title_derived_from_first_prompt() {
        let (_dir, log) = log_from_jsonl(&[SYSTEM, USER]);
        let html = render_session_html(&log.all());
        assert!(html.contains("<title>Hello **world**</title>"));
    }

    #[test]
    fn title_falls_back_without_user_prompt() {
        let (_dir, log) = log_from_jsonl(&[SYSTEM]);
        let html = render_session_html(&log.all());
        assert!(html.contains("<title>aj session</title>"));
    }

    #[test]
    fn derive_title_skips_task_notifications() {
        // A notice precedes the first typed prompt. `derive_title` keys
        // on the stored-wire accessor, which yields `None` for a notice,
        // so the title comes from the real prompt after it.
        let (_dir, log) = log_from_jsonl(&[SYSTEM, NOTIFICATION_ROOT, USER_AFTER_NOTICE]);
        assert_eq!(
            derive_title(&log.all()).as_deref(),
            Some("typed after notice")
        );
    }

    #[test]
    fn task_notification_serializes_with_its_role_and_fields() {
        // The raw entry serializer falls through to the on-disk shape,
        // so a notice rides the island as `role:"task_notification"`
        // with its structured fields (not a user bubble).
        let (_dir, log) =
            log_from_jsonl(&[SYSTEM, USER, ASSISTANT, TOOL_RESULT, NOTIFICATION_TAIL]);
        let html = render_session_html(&log.all());
        let data = decoded_island(html.as_str());
        assert!(
            data.contains("\"role\":\"task_notification\""),
            "notice role not embedded: {data}"
        );
        assert!(data.contains("\"label\":\"cargo build\""), "label missing");
        assert!(data.contains("\"status\":\"succeeded\""), "outcome missing");
        assert!(data.contains("\"body\":\"exit code 0\""), "body missing");
    }

    #[test]
    fn embeds_entries_and_leaf() {
        let (_dir, log) = log_from_jsonl(&[SYSTEM, USER, ASSISTANT, TOOL_RESULT]);
        let html = render_session_html(&log.all());
        let data = decoded_island(html.as_str());
        // The session id, the derived leaf, and the entries all ride in
        // the island (the renderer needs them all).
        let exported: serde_json::Value = serde_json::from_str(&data).unwrap();
        assert_ne!(log.session_id(), "test-session");
        assert_eq!(exported["session_id"], log.session_id());
        let leaf = log.head().expect("tool result");
        assert_ne!(leaf, "t0000001");
        assert_eq!(exported["leaf_id"], *leaf);
        assert_eq!(exported["entries"][3]["id"], *leaf);
        assert_eq!(
            exported["entries"][3]["parent_id"],
            exported["entries"][2]["id"]
        );
        assert!(
            data.contains("\"kind\":\"text\""),
            "tool details not embedded"
        );
        assert!(
            data.contains("read_file /tmp/x"),
            "entry content not embedded"
        );
    }

    #[test]
    fn named_empty_forks_keep_their_own_identity_at_a_shared_tip() {
        let (dir, mut log) = log_from_jsonl(&[SYSTEM, USER]);
        let store = ProjectSessions::new(dir.path().to_path_buf());
        let main = log.current_branch_id().unwrap();
        let fork = log.head().cloned().unwrap();
        let pending = aj_agent::queue::Waiting::Input(
            aj_agent::queue::PendingKind::FollowUp,
            aj_agent::queue::PendingInput::new(vec![UserContent::text("unsubmitted")]),
        );
        let other = log.fork_branch(&fork, vec![], Some(pending)).unwrap();
        log.set_tag(Some("Storage")).unwrap();
        store
            .write_branch_tag(log.session_id(), other, Some("SQLite"))
            .unwrap();
        store
            .write_branch_archived(log.session_id(), other, true)
            .unwrap();
        let snapshot = log.all();
        let html = render_session_html_at(&snapshot, Some(other));
        let data: serde_json::Value = serde_json::from_str(&decoded_island(&html)).unwrap();
        assert_eq!(data["selected_thread"], other.to_string());
        assert_eq!(data["leaf_id"], fork);
        assert_eq!(
            data["threads"],
            serde_json::json!([
                {"id": main.to_string(), "tag": "Storage", "archived": false,
                 "parent_id": null, "fork_entry_id": null, "head_id": fork},
                {"id": other.to_string(), "tag": "SQLite", "archived": true,
                 "parent_id": main.to_string(), "fork_entry_id": fork, "head_id": fork}
            ])
        );
        assert_eq!(data["entries"].as_array().unwrap().len(), 2);
        assert_eq!(
            export_data(&snapshot, Some(aj_session::ThreadId::nil())).selected_thread,
            main.to_string()
        );
    }

    #[test]
    fn export_preserves_account_choices_and_branch_framing() {
        let (dir, mut log) = log_from_jsonl(&[SYSTEM, USER]);
        let store = ProjectSessions::new(dir.path().to_path_buf());
        let fork = log.head().cloned().expect("user head");
        let named = log
            .append(
                AgentId::Main,
                LogEntryKind::AccountChange {
                    provider: "openai".into(),
                    account: Some("</script><b>Work 界</b>".into()),
                },
            )
            .expect("named");
        let branch = log
            .fork_branch(
                &fork,
                vec![LogEntryKind::AccountChange {
                    provider: "anthropic".into(),
                    account: Some("".into()),
                }],
                None,
            )
            .unwrap();
        let mut branch = SessionLog::resume_branch(&store, log.session_id(), branch).unwrap();
        let unnamed_id = branch.head().cloned().unwrap();
        let unnamed = aj_session::EntryRef {
            id: unnamed_id,
            seq: branch.last_seq(),
        };
        let reset = branch
            .append(
                AgentId::Main,
                LogEntryKind::AccountChange {
                    provider: "openai".into(),
                    account: None,
                },
            )
            .expect("reset");
        let html = render_session_html(&branch.all());
        assert!(!data_island(&html).contains('<'));
        let data: serde_json::Value =
            serde_json::from_str(&decoded_island(&html)).expect("export JSON");
        assert_eq!(data["leaf_id"], reset.id);
        for (at, parent, provider, account) in [
            (&named, &fork, "openai", Some("</script><b>Work 界</b>")),
            (&unnamed, &fork, "anthropic", Some("")),
            (&reset, &unnamed.id, "openai", None),
        ] {
            let entry = data["entries"]
                .as_array()
                .unwrap()
                .iter()
                .find(|entry| entry["id"] == at.id)
                .expect("account entry");
            assert_eq!(entry["type"], "account_change");
            assert_eq!(entry["parent_id"], *parent);
            assert_eq!(entry["thread"], "user");
            assert_eq!(entry["provider"], provider);
            assert_eq!(entry["account"], serde_json::json!(account));
        }
    }

    #[test]
    fn export_redacts_env_values_in_the_embedded_entries_without_mutating_the_log() {
        let env = r#"{"id":"e0000001","parent_id":"root0001","timestamp":"2024-01-01T00:00:00Z","thread":"meta","type":"env_change","env":{"BEADS_ACTOR":"session-actor","SECRET_TOKEN":"hunter2"}}"#;
        let user = r#"{"id":"u0000001","parent_id":"root0001","timestamp":"2024-01-01T00:00:01Z","thread":"user","type":"message","message":{"role":"user","content":[{"type":"text","text":"Hello"}],"timestamp":1704067201000}}"#;
        let (dir, log) = log_from_jsonl(&[SYSTEM, env, user]);
        let source_path = dir.path().join("test-session.jsonl");
        let source_bytes = fs::read(&source_path).expect("read source log before export");
        let source_entry = serde_json::to_value(log.all().entries_in_order()[1])
            .expect("serialize in-memory source entry before export");

        let html = render_session_html(&log.all());
        let decoded = decoded_island(&html);
        let data: serde_json::Value =
            serde_json::from_str(&decoded).expect("embedded export data parses");
        let mut expected_entry = source_entry.clone();
        for value in expected_entry["env"]
            .as_object_mut()
            .expect("source env is an object")
            .values_mut()
        {
            *value = serde_json::json!(REDACTED_ENV_VALUE);
        }
        assert_eq!(
            data["entries"][1], expected_entry,
            "the decoded embedded entry must preserve all framing and redact only env values",
        );
        assert!(
            decoded.contains("BEADS_ACTOR"),
            "the decoded entry lost its key"
        );
        assert!(
            decoded.contains(REDACTED_ENV_VALUE),
            "the decoded entry lost the redaction marker"
        );
        assert!(
            !decoded.contains("hunter2"),
            "the env value leaked into the decoded embedded entries"
        );
        assert!(
            !html.contains("hunter2"),
            "the env value leaked into the raw HTML artifact"
        );
        assert_eq!(
            serde_json::to_value(log.all().entries_in_order()[1])
                .expect("serialize in-memory source entry after export"),
            source_entry,
            "export redaction mutated the in-memory log entry",
        );
        assert_eq!(
            fs::read(&source_path).expect("read source log after export"),
            source_bytes,
            "export changed the source log bytes",
        );

        let id = log.session_id().to_owned();
        drop(log);
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let reread =
            SessionLog::resume(&persistence, &id).expect("re-read source log after export");
        let all = reread.all();
        let LogEntryKind::EnvChange { env } = &all.entries_in_order()[1].entry else {
            panic!("source log lost its env entry");
        };
        assert_eq!(
            env,
            &std::collections::BTreeMap::from([
                ("BEADS_ACTOR".to_string(), "session-actor".to_string()),
                ("SECRET_TOKEN".to_string(), "hunter2".to_string()),
            ]),
            "export redaction wrote back into the source log",
        );
    }

    #[test]
    fn export_normalizes_valid_diff_details_without_mutating_log() {
        let legacy = r#"{"id":"t0000001","parent_id":"a0000001","thread":"user","type":"message","message":{"role":"tool_result","tool_call_id":"call-1","tool_name":"edit_file","content":[{"type":"text","text":"legacy model result"}],"details":{"kind":"diff","path":"legacy.rs","before":"same\nold\n","after":"same\nnew\n"},"is_error":false,"timestamp":0}}"#;
        let compact = r#"{"id":"t0000002","parent_id":"t0000001","thread":"user","type":"message","message":{"role":"tool_result","tool_call_id":"call-2","tool_name":"edit_file","content":[{"type":"text","text":"compact model result"}],"details":{"kind":"diff","format":"display-v1","path":"src/\u001b[31mlib.rs","lines":["--- a/src/\u001b[31mlib.rs","+++ b/src/\u001b[31mlib.rs","- old","+ new"]},"is_error":false,"timestamp":0}}"#;
        let (_dir, log) = log_from_jsonl(&[SYSTEM, USER, ASSISTANT, legacy, compact]);

        let html = render_session_html(&log.all());
        let data: serde_json::Value =
            serde_json::from_str(&decoded_island(&html)).expect("export data parses");
        let legacy = &data["entries"][3]["message"]["details"];
        assert_eq!(legacy["format"], "display-v1");
        assert_eq!(legacy["path"], "legacy.rs");
        assert!(legacy.get("before").is_none());
        assert!(legacy.get("after").is_none());
        assert_eq!(legacy["lines"][2], "  same");
        assert_eq!(legacy["lines"][3], "- old");
        assert_eq!(legacy["lines"][4], "+ new");

        let compact = &data["entries"][4]["message"]["details"];
        assert_eq!(compact["format"], "display-v1");
        assert_eq!(compact["path"], "src/lib.rs");
        assert_eq!(compact["lines"][0], "--- a/src/lib.rs");
        assert!(
            compact["lines"]
                .as_array()
                .is_some_and(|lines| { lines.iter().all(serde_json::Value::is_string) })
        );

        let all = log.all();
        let entries = all.entries_in_order();
        let LogEntryKind::Message { message } = &entries[3].entry else {
            panic!("expected message entry");
        };
        let Some(Message::ToolResult(result)) = message.as_stored_wire() else {
            panic!("expected tool result");
        };
        let original = result.details.as_ref().expect("original details");
        assert!(original.get("before").is_some());
        assert!(original.get("after").is_some());
    }

    #[test]
    fn export_omits_only_assistant_replay_signatures() {
        for nested in [false, true] {
            let mut source: serde_json::Value = serde_json::from_str(ASSISTANT).unwrap();
            source["message"]["content"] = serde_json::json!([
                {"type":"thinking", "thinking":"visible", "thinking_signature":"opaque", "redacted":false},
                {"type":"thinking", "thinking":"", "thinking_signature":"encrypted", "redacted":true},
                {"type":"text", "text":"answer", "text_signature":"provider"},
                {"type":"tool_call", "id":"call-1", "name":"lookup", "arguments":{"thinking_signature":"user data"}},
            ]);
            if nested {
                source["message"] = serde_json::json!({
                    "role":"tool_activity", "cell_id":"cell-1", "message":source["message"].clone()
                });
            }
            let (_dir, log) = log_from_jsonl(&[SYSTEM, USER, &source.to_string()]);
            let snapshot = log.all();
            let original = serde_json::to_value(snapshot.entries_in_order()[2]).unwrap();
            let mut expected = original.clone();
            let path = if nested {
                "/message/message/content"
            } else {
                "/message/content"
            };
            let blocks = expected.pointer_mut(path).unwrap().as_array_mut().unwrap();
            for block in blocks.iter_mut() {
                let object = block.as_object_mut().unwrap();
                object.remove("thinking_signature");
                object.remove("text_signature");
            }
            assert_ne!(expected, original);
            let exported: serde_json::Value =
                serde_json::from_str(&decoded_island(&render_session_html(&snapshot))).unwrap();
            assert_eq!(exported["entries"][2], expected);
            assert_eq!(
                serde_json::to_value(snapshot.entries_in_order()[2]).unwrap(),
                original
            );
        }
    }

    #[test]
    fn export_compacts_legacy_text_for_both_tool_wrappers() {
        for nested in [false, true] {
            let mut source: serde_json::Value = serde_json::from_str(TOOL_RESULT).unwrap();
            let text = "a".repeat(200);
            source["message"]["content"] = serde_json::json!([
                {"type":"text", "text":text}, {"type":"text", "text":"last"}
            ]);
            source["message"]["details"]["body"] = format!("{text}\nlast\n").into();
            if nested {
                source["message"] = serde_json::json!({
                    "role":"tool_activity", "cell_id":"cell-1", "message":source["message"].clone()
                });
            }
            let entry: LogEntry = serde_json::from_value(source).unwrap();
            let exported = serde_json::to_value(ExportEntry(&entry)).unwrap();
            let path = if nested {
                "/message/message/details"
            } else {
                "/message/details"
            };
            assert_eq!(
                exported.pointer(path).unwrap(),
                &serde_json::json!({
                    "kind":"text", "summary":"read_file /tmp/x",
                    "body_ref":{"source":"content_text", "join":"\n", "append_newline":true}
                })
            );
            assert_eq!(
                serde_json::to_string(&exported)
                    .unwrap()
                    .matches(&text)
                    .count(),
                1
            );
        }
    }

    #[test]
    fn export_keeps_compact_text_details_without_mutating_log() {
        let compact_text = r#"{"id":"t0000001","parent_id":"a0000001","thread":"user","type":"message","message":{"role":"tool_result","tool_call_id":"call-1","tool_name":"read_file","content":[{"type":"text","text":"first block"},{"type":"text","text":"second block"}],"details":{"kind":"text","summary":"read_file x.rs","body_ref":{"source":"content_text","append_newline":true}},"is_error":false,"timestamp":0}}"#;
        let (_dir, log) = log_from_jsonl(&[SYSTEM, USER, ASSISTANT, compact_text]);

        let html = render_session_html(&log.all());
        let data: serde_json::Value =
            serde_json::from_str(&decoded_island(&html)).expect("export data parses");
        assert_eq!(
            data["entries"][3]["message"]["details"],
            serde_json::json!({
                "kind": "text",
                "summary": "read_file x.rs",
                "body_ref": {"source": "content_text", "append_newline": true},
            })
        );

        let all = log.all();
        let entries = all.entries_in_order();
        let LogEntryKind::Message { message } = &entries[3].entry else {
            panic!("expected message entry");
        };
        let Some(Message::ToolResult(result)) = message.as_stored_wire() else {
            panic!("expected tool result");
        };
        let original = result.details.as_ref().expect("original details");
        assert_eq!(original["body_ref"]["source"], "content_text");
        assert!(original.get("body").is_none());
    }

    #[test]
    fn export_normalizes_tool_activity_without_unwrapping_or_mutating_it() {
        for details in [
            serde_json::json!({"kind": "text", "summary": "nested", "body_ref": {"source": "content_text", "append_newline": true}}),
            serde_json::json!({"kind": "diff", "path": "nested.rs", "before": "old\n", "after": "new\n"}),
        ] {
            let mut source: serde_json::Value = serde_json::from_str(TOOL_RESULT).unwrap();
            source["message"]["details"] = details.clone();
            source["message"] = serde_json::json!({
                "role": "tool_activity", "cell_id": "cell-1", "message": source["message"].clone()
            });
            let line = source.to_string();
            let (_dir, log) = log_from_jsonl(&[SYSTEM, USER, ASSISTANT, &line]);
            let before = serde_json::to_value(log.all().entries_in_order()[3]).unwrap();
            let data: serde_json::Value =
                serde_json::from_str(&decoded_island(&render_session_html(&log.all()))).unwrap();
            let wrapper = &data["entries"][3]["message"];
            assert_eq!(wrapper["role"], "tool_activity");
            assert_eq!(wrapper["cell_id"], "cell-1");
            assert_eq!(wrapper["message"]["tool_call_id"], "call-1");
            let normalized = &wrapper["message"]["details"];
            if details["kind"] == "text" {
                assert_eq!(normalized, &details);
            } else {
                assert_eq!(normalized["format"], "display-v1");
            }
            assert_eq!(
                serde_json::to_value(log.all().entries_in_order()[3]).unwrap(),
                before
            );
        }
    }

    #[test]
    fn export_preserves_malformed_text_references() {
        let malformed = r#"{"id":"t0000001","parent_id":"a0000001","thread":"user","type":"message","message":{"role":"tool_result","tool_call_id":"call-1","tool_name":"read_file","content":[{"type":"text","text":"model result"}],"details":{"kind":"text","summary":"read_file x.rs","body_ref":{"source":"content_text","append_newline":"yes"}},"is_error":false,"timestamp":0}}"#;
        let (_dir, log) = log_from_jsonl(&[SYSTEM, USER, ASSISTANT, malformed]);

        let source: serde_json::Value = serde_json::from_str(malformed).expect("source entry");
        let html = render_session_html(&log.all());
        let exported: serde_json::Value =
            serde_json::from_str(&decoded_island(&html)).expect("export data parses");

        assert_eq!(
            exported["entries"][3]["message"]["details"],
            source["message"]["details"]
        );
    }

    #[test]
    fn export_preserves_non_diff_detail_extensions() {
        let text = r#"{"id":"t0000001","parent_id":"a0000001","thread":"user","type":"message","message":{"role":"tool_result","tool_call_id":"call-1","tool_name":"read_file","content":[{"type":"text","text":"model result"}],"details":{"kind":"text","summary":"read_file x.rs","body":"body","extension":{"version":2,"enabled":true}},"is_error":false,"timestamp":0}}"#;
        let (_dir, log) = log_from_jsonl(&[SYSTEM, USER, ASSISTANT, text]);

        let source: serde_json::Value = serde_json::from_str(text).expect("source entry parses");
        let html = render_session_html(&log.all());
        let exported: serde_json::Value =
            serde_json::from_str(&decoded_island(&html)).expect("export data parses");
        assert_eq!(
            exported["entries"][3]["message"]["details"],
            source["message"]["details"]
        );
    }

    #[test]
    fn data_island_is_inert_base64() {
        // The base64 payload contains no `<`, so it cannot open or close a
        // tag inside its surrounding script element, no matter what a
        // prompt contains. The original tag-like text round-trips once
        // decoded.
        let user = r#"{"id":"u0000001","parent_id":"root0001","thread":"user","type":"message","message":{"role":"user","content":[{"type":"text","text":"</script><!--<script>x"}],"timestamp":1704067201000}}"#;
        let (_dir, log) = log_from_jsonl(&[SYSTEM, user]);
        let html = render_session_html(&log.all());
        assert!(
            !data_island(html.as_str()).contains('<'),
            "raw '<' leaked into the data island"
        );
        assert!(
            decoded_island(html.as_str()).contains("</script><!--<script>x"),
            "prompt text did not round-trip through the island"
        );
    }

    #[test]
    fn title_is_escaped() {
        let user = r#"{"id":"u0000001","parent_id":"root0001","thread":"user","type":"message","message":{"role":"user","content":[{"type":"text","text":"<b>hi</b>"}],"timestamp":1704067201000}}"#;
        let (_dir, log) = log_from_jsonl(&[SYSTEM, user]);
        let html = render_session_html(&log.all());
        assert!(html.contains("<title>&lt;b&gt;hi&lt;/b&gt;</title>"));
    }

    #[test]
    fn embedded_scripts_cannot_break_out() {
        // The vendored library and the renderer are inlined raw into
        // `<script>` elements. A literal `</script` is the one sequence
        // that would terminate the element early and break the page, so
        // no embedded asset may contain it (case-insensitive). The
        // `<!--`/`<script` script-data escape only bites when a
        // `</script` follows, so guarding this sequence is sufficient.
        for (name, js) in [("marked", MARKED_JS), ("app", APP_JS)] {
            assert!(
                !js.to_ascii_lowercase().contains("</script"),
                "{name} contains a script-closing sequence"
            );
        }

        // The document has exactly three script elements (data island,
        // marked, renderer). A drift here means an asset leaked an extra
        // terminator.
        let (_dir, log) = log_from_jsonl(&[SYSTEM, USER, ASSISTANT, TOOL_RESULT]);
        let html = render_session_html(&log.all());
        assert_eq!(
            html.matches("</script>").count(),
            3,
            "script element count drifted"
        );

        // The license text sits in an HTML comment, so it must not
        // contain `-->` (which would end the comment early).
        assert!(
            !MARKED_LICENSE.contains("-->"),
            "marked license ends the comment"
        );
    }

    #[test]
    fn island_round_trips_export_envelope() {
        let (_dir, log) = log_from_jsonl(&[SYSTEM, USER, ASSISTANT, TOOL_RESULT]);
        let html = render_session_html(&log.all());
        // Decoding the island yields exactly the canonical export data before
        // the gzip and base64 transport steps.
        let all = log.all();
        let data = export_data(&all, None);
        let expected = serde_json::to_string(&data).expect("serialize envelope");
        assert_eq!(decoded_island(html.as_str()), expected);
    }

    #[test]
    fn embeds_license_text() {
        let (_dir, log) = log_from_jsonl(&[SYSTEM, USER]);
        let html = render_session_html(&log.all());
        assert!(
            html.contains("Permission is hereby granted"),
            "MIT text missing"
        );
    }

    /// Run the client-side renderer (`template.js`) against a fixture
    /// under node, gating the escaping and sanitization that only the
    /// JavaScript enforces. Skipped when node is not installed, so it
    /// covers the renderer wherever node exists without forcing it.
    #[test]
    fn renderer_smoke_test_passes() {
        use std::process::Command;
        let script = concat!(env!("CARGO_MANIFEST_DIR"), "/assets/export/smoke_test.mjs");
        // `node` may be Bun's shim, which caches a transpiled script this
        // large under HOME. A test owns what it writes, so turn that off.
        // Node itself ignores the variable.
        match Command::new("node")
            .arg(script)
            .env("BUN_RUNTIME_TRANSPILER_CACHE_PATH", "0")
            .output()
        {
            Ok(out) => assert!(
                out.status.success(),
                "renderer smoke test failed:\n{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr),
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                eprintln!("skipping renderer smoke test: node not found");
            }
            Err(e) => panic!("failed to run node: {e}"),
        }
    }
}
