//! Prompt-history extraction from stored sessions.
//!
//! A session's entries are the authoritative account of every prompt a
//! user submitted in a project, so prompt-history search reads them and
//! keeps no history of its own. The prompt index selects user
//! messages across the requested projects at one snapshot. A session file
//! that was never imported yields no prompts. A session that
//! cannot be read yields no prompts and does not end the scan.
//!
//! [`recent_history_streaming`] ranks prompts by their recorded timestamps for
//! server-side history search. Editor recall uses client-local history and
//! already-loaded session entries instead of scanning stored sessions.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use aj_agent::message::{AgentMessage, AgentMessageKind};
use aj_models::types::{Message, UserContent};

use crate::log::{LogEntry, LogEntryKind, ThreadKind};
use crate::persistence::ProjectSessions;

/// One recallable prompt plus the project it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptEntry {
    /// The full prompt text, recalled verbatim into the editor.
    pub text: String,
    /// Project label (the `~/.aj/sessions` subdirectory name). `None`
    /// for the current-workspace scan, where the project is implicit.
    pub project: Option<String>,
}

/// A submitted prompt with its persisted time.
#[derive(Debug, Clone)]
pub struct RecordedPrompt {
    pub entry: PromptEntry,
    pub timestamp: chrono::DateTime<chrono::Utc>,
}

/// Retain the newest occurrence of each trimmed text, newest first, capped at
/// `max`. Used by both scans and merges of independently read hosts.
///
/// The sort is stable, so prompts with equal timestamps keep the order they
/// were given in. Callers hand over each thread's prompts newest first,
/// which is the only recency a session without per-entry timestamps records.
pub fn retain_recent(prompts: &mut Vec<RecordedPrompt>, max: usize) {
    prompts.sort_by(|a, b| b.timestamp.cmp(&a.timestamp));
    let mut seen = HashSet::new();
    prompts.retain_mut(|prompt| {
        if seen.len() == max {
            return false;
        }
        let text = &mut prompt.entry.text;
        if text.trim().len() != text.len() {
            *text = text.trim().to_owned();
        }
        !text.is_empty() && seen.insert(text.clone())
    });
}

/// How often [`recent_history_streaming`] emits a provisional snapshot.
///
/// Each one is the whole history so far, up to `max` prompts, and a store
/// holds thousands of sessions, so one per session would cost the consumer far
/// more than its readers can see. Readers already paint at about this rate.
const EMIT_INTERVAL: Duration = Duration::from_millis(100);

/// Scan every session, emitting provisional newest-first snapshots capped at `max`.
/// A session's identity or traversal position cannot exclude a newer prompt in another
/// session. Cancellation is cooperative, including within large sessions.
///
/// The first session's snapshot is emitted at once and later ones at most every
/// [`EMIT_INTERVAL`]. A scan that is not cancelled ends on the snapshot of
/// everything it read, also when it fails partway. A cancelled one emits
/// nothing further.
pub fn recent_history_streaming(
    persistence: &ProjectSessions,
    all: bool,
    max: usize,
    cancel: &dyn Fn() -> bool,
    emit: &mut dyn FnMut(Vec<RecordedPrompt>),
) -> std::io::Result<()> {
    if max == 0 || cancel() {
        return Ok(());
    }
    let mut recent = Vec::new();
    let mut last: Option<Instant> = None;
    let mut pending = false;
    let Some(store) = persistence.sqlite_reader().map_err(std::io::Error::other)? else {
        return Ok(());
    };
    let scanned = store
        .scan_prompt_sessions(all, cancel, |project, mut prompts| {
            let label = if project == persistence.project_id() {
                persistence
                    .sessions_dir()
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
            } else {
                project.into()
            };
            for prompt in &mut prompts {
                prompt.entry.project = all.then(|| label.to_string());
            }
            recent.extend(prompts);
            // Rank at display cadence, not once per session. Between
            // snapshots prune only after another window's worth of input.
            // A discarded text already has max distinct texts ahead of it.
            pending = last.is_some_and(|at| at.elapsed() < EMIT_INTERVAL);
            if !pending || recent.len() >= max.saturating_mul(2) {
                retain_recent(&mut recent, max);
            }
            if !pending && !cancel() {
                last = Some(Instant::now());
                emit(recent.clone());
            }
        })
        .map_err(std::io::Error::other);
    if pending && !cancel() {
        retain_recent(&mut recent, max);
        emit(recent);
    }
    scanned
}

pub(crate) fn recorded_prompt(
    entry: &LogEntry,
    fallback: chrono::DateTime<chrono::Utc>,
) -> Option<RecordedPrompt> {
    if !matches!(entry.thread, ThreadKind::Main) {
        return None;
    }
    let LogEntryKind::Message { message } = &entry.entry else {
        return None;
    };
    let text = extract_user_prompt_text(message)?;
    let message_time = match &message.kind {
        AgentMessageKind::Wire(Message::User(user)) if user.timestamp > 0 => {
            chrono::DateTime::from_timestamp_millis(user.timestamp)
        }
        _ => None,
    };
    Some(RecordedPrompt {
        entry: PromptEntry {
            text,
            project: None,
        },
        timestamp: entry.timestamp.or(message_time).unwrap_or(fallback),
    })
}

/// Join a user message's text blocks with a newline. `None` when there
/// is no text content (a tool-result message or an assistant message).
pub(crate) fn extract_user_prompt_text(msg: &AgentMessage) -> Option<String> {
    let user = match &msg.kind {
        AgentMessageKind::Wire(Message::User(u)) => u,
        _ => return None,
    };
    let parts: Vec<&str> = user
        .content
        .iter()
        .filter_map(|c| match c {
            UserContent::Text(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n"))
    }
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::io::Write;
    use std::path::Path;

    use tempfile::TempDir;
    use uuid::Uuid;

    use super::*;

    /// A scratch directory for one test, removed when the returned guard
    /// drops. The label rides in the name so a leftover directory from a
    /// crashed run still says which test made it.
    fn scratch_dir(label: &str) -> TempDir {
        TempDir::with_prefix(format!("aj-history-scan-{label}-")).expect("create temp dir")
    }

    fn session_at(time: &str) -> Uuid {
        crate::sqlite::migration_uuid(Some(time.parse().unwrap()))
    }

    fn user_line(text: &str) -> String {
        serde_json::to_string(&serde_json::json!({
            "id": Uuid::now_v7(),
            "thread": "user",
            "type": "message",
            "message": {
                "role": "user",
                "content": [{"type": "text", "text": text}],
                "timestamp": 0,
            },
        }))
        .unwrap()
    }

    /// A persisted task notification line: `role:"task_notification"`,
    /// the on-disk shape the drain writes.
    fn notification_line(body: &str) -> String {
        serde_json::to_string(&serde_json::json!({
            "id": Uuid::now_v7(),
            "thread": "user",
            "type": "message",
            "message": {
                "role": "task_notification",
                "label": "cargo build",
                "kind": "bash",
                "outcome": {"status": "succeeded"},
                "body": body,
            },
        }))
        .unwrap()
    }

    fn write_jsonl(dir: &Path, name: &str, lines: &[String]) {
        let path = dir.join(format!("{name}.jsonl"));
        let mut f = File::create(&path).unwrap();
        for line in lines {
            writeln!(f, "{line}").unwrap();
        }
    }

    fn write_sqlite(dir: &Path, name: Uuid, lines: &[String]) {
        write_sqlite_to(&ProjectSessions::new(dir.to_path_buf()), name, lines);
    }

    fn write_sqlite_to(persistence: &ProjectSessions, name: Uuid, lines: &[String]) {
        let mut entries: Vec<LogEntry> = lines
            .iter()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        for index in 1..entries.len() {
            entries[index].parent_id = Some(entries[index - 1].id.clone());
        }
        let mut store = persistence.sqlite_writer().unwrap();
        let (now, none) = (chrono::Utc::now(), Default::default());
        crate::jsonl::import_entries(&mut store, &name.to_string(), &entries, now, &none).unwrap();
    }

    #[test]
    fn recent_history_uses_sqlite_authority_across_projects() {
        let root = scratch_dir("mixed");
        let project = root.path().join("project");
        let other = root.path().join("other");
        let database = root.path().join("sessions.sqlite3");
        let persistence =
            ProjectSessions::for_project(database.clone(), project.clone(), "project".into());
        let other_store = ProjectSessions::for_project(database, other, "other".into());
        std::fs::create_dir(&project).unwrap();
        let older = session_at("2024-01-01T00:00:00Z");
        let newer = session_at("2024-02-01T00:00:00Z");
        let mut latest: serde_json::Value =
            serde_json::from_str(&user_line("latest recorded")).unwrap();
        latest["timestamp"] = serde_json::json!("2025-01-01T00:00:00Z");
        write_sqlite_to(
            &persistence,
            older,
            &[latest.to_string(), user_line("shared")],
        );
        // A session file that was never imported contributes nothing.
        write_jsonl(
            &project,
            "2023-01-01-00-00-00-000",
            &[user_line("never imported")],
        );
        let mut subagent: serde_json::Value =
            serde_json::from_str(&user_line("not submitted by user")).unwrap();
        subagent["thread"] = serde_json::json!("subagent");
        subagent["agent_id"] = serde_json::json!(1);
        write_sqlite_to(
            &persistence,
            newer,
            &[
                user_line(" shared "),
                user_line("sqlite"),
                subagent.to_string(),
                notification_line("not a prompt"),
                user_line("  "),
            ],
        );
        // An imported identity can retain a source that differs from SQLite.
        write_jsonl(&project, &newer.to_string(), &[user_line("stale source")]);
        write_sqlite_to(
            &other_store,
            session_at("2024-02-01T00:00:00Z"),
            &[user_line("other project")],
        );
        std::fs::write(
            project.join("sessions.sqlite3"),
            b"ignored intermediate store",
        )
        .unwrap();
        assert_eq!(
            persistence.list_sessions().unwrap().len(),
            2,
            "only SQLite sessions are listed"
        );
        assert!(persistence.in_database(&newer.to_string()).unwrap());
        assert!(project.join(format!("{newer}.jsonl")).exists());

        // A bad entry discards its session, not healthy sessions elsewhere.
        for (session, damage) in [
            (session_at("2024-03-01T00:00:00Z"), "'invalid JSON'"),
            (session_at("2024-04-01T00:00:00Z"), "CAST(x'ff' AS TEXT)"),
        ] {
            write_sqlite_to(
                &persistence,
                session,
                &[
                    user_line("before damaged entry"),
                    user_line("damaged entry"),
                    user_line("after damaged entry"),
                ],
            );
            let database = rusqlite::Connection::open(persistence.sqlite_path()).unwrap();
            let changed = database
                .execute(
                    &format!(
                        "UPDATE entries SET entry = {damage} WHERE seq = 2 AND thread IN
                     (SELECT id FROM threads WHERE session = ?1)"
                    ),
                    [session],
                )
                .unwrap();
            assert_eq!(changed, 1, "damaged exactly the intended entry");
        }

        // Unrelated legacy directories cannot hide SQLite prompts.
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            std::fs::create_dir(root.path().join(std::ffi::OsString::from_vec(vec![0xff])))
                .unwrap();
        }

        let mut recent = Vec::new();
        recent_history_streaming(&persistence, true, 10, &|| false, &mut |p| recent = p).unwrap();
        assert_eq!(
            recent
                .iter()
                .map(|p| (p.entry.text.as_str(), p.entry.project.as_deref()))
                .collect::<Vec<_>>(),
            [
                ("latest recorded", Some("project")),
                ("other project", Some("other")),
                ("sqlite", Some("project")),
                ("shared", Some("project"))
            ]
        );
        assert_eq!(
            recent[2].timestamp,
            "2024-02-01T00:00:00Z"
                .parse::<chrono::DateTime<chrono::Utc>>()
                .unwrap()
        );

        recent_history_streaming(&persistence, false, 1, &|| false, &mut |p| recent = p).unwrap();
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].entry.text, "latest recorded");
        assert!(recent[0].entry.project.is_none());
    }

    #[test]
    fn recall_breaks_ties_after_resolving_timestamp_fallbacks() {
        let dir = scratch_dir("recall-ties");
        let store = ProjectSessions::new(dir.path().to_path_buf());
        let at = "2024-01-02T00:00:00Z";
        let mut explicit: serde_json::Value = serde_json::from_str(&user_line("explicit")).unwrap();
        explicit["timestamp"] = at.into();
        let mut message: serde_json::Value = serde_json::from_str(&user_line("message")).unwrap();
        message["message"]["timestamp"] = at
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap()
            .timestamp_millis()
            .into();
        write_sqlite_to(
            &store,
            session_at(at),
            &[
                explicit.to_string(),
                message.to_string(),
                user_line("session"),
            ],
        );
        let mut recent = Vec::new();
        recent_history_streaming(&store, false, 3, &|| false, &mut |p| recent = p).unwrap();
        assert_eq!(
            recent
                .iter()
                .map(|p| p.entry.text.as_str())
                .collect::<Vec<_>>(),
            ["session", "message", "explicit"]
        );
    }

    #[test]
    fn sqlite_history_reads_a_long_session_and_cancels_without_emitting_partial_batches() {
        let dir = scratch_dir("sqlite-pages");
        let count = 769;
        let lines: Vec<_> = (0..count)
            .map(|i| user_line(&format!("prompt {i}")))
            .collect();
        write_sqlite(dir.path(), Uuid::now_v7(), &lines);
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let mut history = Vec::new();
        recent_history_streaming(&persistence, false, count, &|| false, &mut |p| history = p)
            .unwrap();
        assert_eq!(history.len(), count);
        assert_eq!(
            history.first().unwrap().entry.text,
            format!("prompt {}", count - 1)
        );
        assert_eq!(history.last().unwrap().entry.text, "prompt 0");

        let polls = std::cell::Cell::new(0);
        let cancel = || {
            polls.set(polls.get() + 1);
            polls.get() >= 4
        };
        let mut partial = Vec::new();
        recent_history_streaming(&persistence, false, count, &cancel, &mut |p| partial = p)
            .unwrap();
        assert!(polls.get() >= 4, "must poll within a session");
        assert!(
            partial.is_empty(),
            "cancelled session must not emit older prompts"
        );
    }

    #[test]
    fn recent_history_preserves_extraction_and_deterministic_fallback_time() {
        let dir = scratch_dir("recorded");
        let stem = session_at("2024-01-01T00:00:00Z");
        let mut blocks: serde_json::Value = serde_json::from_str(&user_line(" first ")).unwrap();
        blocks["message"]["content"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({"type": "text", "text": "second "}));
        let mut sub = blocks.clone();
        sub["thread"] = serde_json::json!("subagent");
        serde_json::from_value::<LogEntry>(sub.clone()).expect("valid subagent fixture");
        sub["id"] = serde_json::json!(Uuid::now_v7());
        sub["agent_id"] = serde_json::json!(1);
        write_sqlite(
            dir.path(),
            stem,
            &[
                blocks.to_string(),
                user_line(" "),
                sub.to_string(),
                notification_line("not a prompt"),
                user_line("last"),
            ],
        );
        let mut first = Vec::new();
        recent_history_streaming(
            &ProjectSessions::new(dir.path().to_path_buf()),
            false,
            2000,
            &|| false,
            &mut |p| first = p,
        )
        .unwrap();
        assert_eq!(
            first
                .iter()
                .map(|p| p.entry.text.as_str())
                .collect::<Vec<_>>(),
            ["last", "first \nsecond"]
        );
        let expected = "2024-01-01T00:00:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap();
        assert!(first.iter().all(|p| p.timestamp == expected));
        let mut second = Vec::new();
        recent_history_streaming(
            &ProjectSessions::new(dir.path().to_path_buf()),
            false,
            2000,
            &|| false,
            &mut |p| second = p,
        )
        .unwrap();
        assert_eq!(
            first.iter().map(|p| &p.entry.text).collect::<Vec<_>>(),
            second.iter().map(|p| &p.entry.text).collect::<Vec<_>>(),
            "equal fallback timestamps keep newest-line-first order across scans"
        );
    }

    #[test]
    fn recent_history_emits_before_completion_and_cancels_between_files() {
        let dir = scratch_dir("ranked-cancel");
        write_sqlite(
            dir.path(),
            session_at("2024-01-01T00:00:00Z"),
            &[user_line("first")],
        );
        write_sqlite(
            dir.path(),
            session_at("2024-01-02T00:00:00Z"),
            &[user_line("second")],
        );
        let cancelled = std::cell::Cell::new(false);
        let mut batches = Vec::new();
        recent_history_streaming(
            &ProjectSessions::new(dir.path().to_path_buf()),
            false,
            2000,
            &|| cancelled.get(),
            &mut |p| {
                batches.push(p);
                cancelled.set(true);
            },
        )
        .unwrap();
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0][0].entry.text, "first");
    }

    /// A store of many logs costs its consumer a handful of snapshots rather
    /// than one per file: the first at once, the last complete.
    #[test]
    fn recent_history_paces_snapshots_and_ends_complete() {
        const FILES: usize = 64;
        let dir = scratch_dir("ranked-paced");
        for index in 0..FILES {
            let text = format!("prompt {index}");
            write_sqlite(dir.path(), Uuid::now_v7(), &[user_line(&text)]);
        }
        let mut batches: Vec<Vec<RecordedPrompt>> = Vec::new();
        recent_history_streaming(
            &ProjectSessions::new(dir.path().to_path_buf()),
            false,
            2000,
            &|| false,
            &mut |p| batches.push(p),
        )
        .unwrap();
        // Scanning this store takes a few milliseconds. The bound leaves room
        // for a machine a hundred times slower.
        assert!(
            batches.len() < FILES / 4,
            "{} snapshots for {FILES} files: the scan emits per file",
            batches.len(),
        );
        assert_eq!(
            batches.first().map(Vec::len),
            Some(1),
            "the first file's snapshot is not held back",
        );
        assert_eq!(
            batches.last().map(Vec::len),
            Some(FILES),
            "the final snapshot holds every file's prompt",
        );
    }
}
