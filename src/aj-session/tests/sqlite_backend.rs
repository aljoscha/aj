//! The session store and JSONL import, through the public session API.

#[path = "sqlite_backend/sessions.rs"]
mod sessions;

use sessions::{
    a_generated_session, a_long_compacted_session, add, append, call, message, project, result,
    tool_turn,
};

use aj_agent::events::AgentId;
use aj_agent::message::{AgentMessage, TaskNotification};
use aj_models::types::{
    AssistantContent, AssistantMessage, Message, ToolResultMessage, UserContent, UserMessage,
};
use aj_session::{
    Journal, LogEntryKind, MigrationResult, ProjectSessions, SessionError, SessionLock, SessionLog,
    fail_sqlite_commits, jsonl_session, migrate_all_jsonl,
};

fn add_as(log: &mut SessionLog, id: &str, text: &str) -> String {
    let mut message = AgentMessage::wire(Message::User(UserMessage::text(text)));
    message.set_id(id.to_owned());
    let entry = LogEntryKind::Message { message };
    log.append(AgentId::Main, entry).unwrap().id
}

fn turn_lines(n: usize) -> [String; 3] {
    [
        format!("user: prompt {n}"),
        format!("call call-{n}"),
        format!("result call-{n}: output {n}"),
    ]
}

/// What the main agent's transcript is built from at `head`, as a host
/// reads it from the store: the stored branch from where its model
/// context starts, then the draft the agent is on when `head` is part of
/// it.
fn branch_at(log: &SessionLog, head: &String) -> aj_session::LogSnapshot {
    match log.branch_read_at(head).unwrap() {
        Some(read) => read.read().unwrap(),
        None => log.branch(AgentId::Main).unwrap(),
    }
}

/// The model context of the branch ending at `head`, one line per message.
fn context(log: &SessionLog, head: &String) -> Vec<String> {
    let text = |content: &[UserContent]| -> String {
        let texts = content.iter().map(|part| match part {
            UserContent::Text(text) => text.text.as_str(),
            UserContent::Image(_) => "image",
        });
        texts.collect()
    };
    let read = branch_at(log, head);
    let messages = read.linearize(head, AgentId::Main).agent_messages();
    let wire = messages
        .iter()
        .filter_map(|m| m.to_projected_wire(TaskNotification::as_stored));
    wire.map(|message| match message {
        Message::User(user) => match text(&user.content) {
            text if text.contains("SUMMARY") => "summary".into(),
            text if text.starts_with("The following user messages are retained") => {
                "retained:".into()
            }
            text => format!("user: {text}"),
        },
        Message::Assistant(assistant) => {
            let parts = assistant.content.iter().map(|part| match part {
                AssistantContent::Text(text) => format!("assistant: {}", text.text),
                AssistantContent::ToolCall(call) => format!("call {}", call.id),
                AssistantContent::Thinking(_) => "thinking".into(),
            });
            parts.collect::<Vec<_>>().join(" + ")
        }
        Message::ToolResult(result) => {
            format!("result {}: {}", result.tool_call_id, text(&result.content))
        }
    })
    .collect()
}

/// A project scope under `root`, sharing `root/sessions.sqlite3`.
fn legacy_session(store: &ProjectSessions, text: &str) -> (String, std::path::PathBuf) {
    jsonl_session(store, |log| {
        append(log, text);
    })
}

fn prompts(store: &ProjectSessions) -> Vec<String> {
    let mut history = Vec::new();
    aj_session::prompt_history::recent_history_streaming(store, false, 10, &|| false, &mut |p| {
        history = p
    })
    .unwrap();
    history
        .into_iter()
        .map(|prompt| prompt.entry.text)
        .collect()
}

#[test]
fn new_sessions_share_one_database_and_stay_project_scoped() {
    let root = tempfile::tempdir().unwrap();
    let (one, two) = (project(root.path(), "one"), project(root.path(), "two"));

    let mut log = SessionLog::create(&one).unwrap();
    let id = log.session_id().to_owned();
    // A label and an archive marker may precede the first entry. They wait
    // with the log, and nothing is stored for a session that is abandoned.
    let mut abandoned = SessionLog::create(&one).unwrap();
    let abandoned_id = abandoned.session_id().to_owned();
    for log in [&mut log, &mut abandoned] {
        log.set_tag(Some("label")).unwrap();
        log.set_archived(true).unwrap();
        assert!(log.set_tag(Some(" not normalized ")).is_err());
    }
    drop(abandoned);
    assert!(one.list_sessions().unwrap().is_empty());
    assert_eq!(one.read_tag(&id).unwrap(), None);
    assert!(
        !one.sqlite_path().exists(),
        "a label alone stored something"
    );

    append(&mut log, "one prompt");
    assert!(!one.in_database(&abandoned_id).unwrap());
    assert!(
        one.listing()
            .unwrap()
            .iter()
            .filter(|session| session.tag.is_some())
            .count()
            == 1
            && one
                .listing()
                .unwrap()
                .into_iter()
                .filter(|row| row.archived)
                .map(|row| row.metadata.session_id)
                .collect::<Vec<_>>()
                == [id.clone()]
    );
    // Once stored, a label is committed as it is set.
    log.set_tag(Some("renamed")).unwrap();
    assert_eq!(one.read_tag(&id).unwrap().as_deref(), Some("renamed"));
    log.set_tag(Some("label")).unwrap();
    append(&mut SessionLog::create(&two).unwrap(), "two prompt");
    drop(log);

    assert!(one.in_database(&id).unwrap());
    assert_eq!(one.list_sessions().unwrap().len(), 1);
    assert_eq!(prompts(&one), ["one prompt"]);
    assert_eq!(prompts(&two), ["two prompt"]);
    assert_eq!(one.read_tag(&id).unwrap().as_deref(), Some("label"));
    assert!(one.read_archived(&id).unwrap());
    assert!(two.session_metadata(&id).unwrap().is_none());
    assert_eq!(two.read_tag(&id).unwrap(), None);
    assert_eq!(SessionLog::resume(&one, &id).unwrap().last_seq(), 1);
    // Nothing is written to the legacy per-project layout.
    assert!(!one.sessions_dir().join(format!("{id}.jsonl")).exists());
    assert!(!one.sessions_dir().join("meta").exists());
}

/// Give a session file the sidecars of a labelled and archived session, as
/// a build from before the database left them.
fn write_sidecars(store: &ProjectSessions, id: &str) {
    let meta = store.sessions_dir().join("meta");
    std::fs::create_dir_all(&meta).unwrap();
    std::fs::write(meta.join(format!("{id}.tag")), "label\n").unwrap();
    std::fs::write(meta.join(format!("{id}.archived")), "").unwrap();
}

/// A JSONL file without entries is not imported. Its sidecars' label and
/// archive marker are stored with the session once it has an entry.
#[test]
fn an_empty_jsonl_session_keeps_its_sidecar_labels_when_it_is_stored() {
    let root = tempfile::tempdir().unwrap();
    let store = project(root.path(), "p");
    let id = "2024-01-01-00-00-00-000";
    std::fs::create_dir_all(store.sessions_dir()).unwrap();
    std::fs::write(store.sessions_dir().join(format!("{id}.jsonl")), "").unwrap();
    write_sidecars(&store, id);

    let mut log = SessionLog::resume(&store, id).unwrap();
    assert!(!store.in_database(id).unwrap());
    append(&mut log, "prompt");
    drop(log);
    // The database answers now, not the sidecars.
    std::fs::remove_dir_all(store.sessions_dir().join("meta")).unwrap();
    assert_eq!(store.read_tag(id).unwrap().as_deref(), Some("label"));
    assert!(store.read_archived(id).unwrap());
}

#[test]
fn migration_preserves_history_and_makes_sqlite_authoritative() {
    let root = tempfile::tempdir().unwrap();
    let store = project(root.path(), "p");
    let mut entries = serde_json::Value::Null;
    let (id, path) = jsonl_session(&store, |log| {
        let first = append(log, "root");
        append(log, "abandoned branch");
        log.set_head(first).unwrap();
        let chosen = append(log, "selected branch");
        log.start_run(7, chosen, message("child")).unwrap();
        entries = serde_json::to_value(log.all().entries_in_order()).unwrap();
    });
    write_sidecars(&store, &id);
    let source = std::fs::read(&path).unwrap();

    assert_eq!(store.migrate_jsonl(&id).unwrap(), MigrationResult::Imported);
    assert!(store.in_database(&id).unwrap());
    assert_eq!(store.list_sessions().unwrap().len(), 1);
    assert_eq!(store.read_tag(&id).unwrap().as_deref(), Some("label"));
    assert!(store.read_archived(&id).unwrap());
    let mut restored = SessionLog::resume(&store, &id).unwrap();
    assert_eq!(
        serde_json::to_value(store.read_entries(&id).unwrap()).unwrap(),
        entries
    );
    // What the reopened log reads for its agents is the selected branch
    // and the sub-agent's run on it, not the abandoned branch.
    let branch = restored.branch(AgentId::Main).unwrap();
    let run = restored.branch(AgentId::Sub(7)).unwrap();
    assert_eq!((restored.len(), branch.held(), run.held()), (4, 2, 1));
    // The exported history contains the original entries in order.
    let exported = store.export_jsonl(&id, &root.path().join("out")).unwrap();
    assert_eq!(
        serde_json::to_value(aj_session::read_jsonl(&exported).unwrap()).unwrap(),
        entries
    );

    // Later work and label edits land in SQLite and survive a retry. The
    // retained source and its sidecars no longer supply any state, also
    // when they change.
    append(&mut restored, "after import");
    drop(restored);
    store.write_tag(&id, None).unwrap();
    let sidecar = store.sessions_dir().join("meta").join(format!("{id}.tag"));
    std::fs::write(sidecar, "changed\n").unwrap();
    assert_eq!(
        store.migrate_jsonl(&id).unwrap(),
        MigrationResult::AlreadyImported
    );
    assert_eq!(store.read_tag(&id).unwrap(), None);
    assert_eq!(SessionLog::resume(&store, &id).unwrap().last_seq(), 5);
    assert_eq!(std::fs::read(&path).unwrap(), source);
}

#[test]
fn migration_refuses_busy_and_damaged_sources_without_touching_them() {
    use std::io::Write;
    let root = tempfile::tempdir().unwrap();
    let store = project(root.path(), "p");

    let (busy, _) = legacy_session(&store, "busy");
    let lock = SessionLock::try_acquire(&store, &busy, "another host")
        .unwrap()
        .unwrap();
    for attempt in [
        store.check_jsonl_migration(&busy),
        store.migrate_jsonl(&busy),
    ] {
        assert!(matches!(attempt, Err(SessionError::MigrationBusy(_))));
    }
    drop(lock);

    // A malformed entry that has its newline is not an interrupted write.
    let (damaged, path) = legacy_session(&store, "damaged");
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    file.write_all(b"{\"id\":\n").unwrap();
    let bytes = std::fs::read(&path).unwrap();
    assert!(store.check_jsonl_migration(&damaged).is_err());
    assert!(store.migrate_jsonl(&damaged).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), bytes);

    for id in [&busy, &damaged] {
        assert!(!store.in_database(id).unwrap());
    }
    assert!(!store.sqlite_path().exists());
}

#[test]
fn dry_run_predicts_the_import_without_creating_state() {
    let root = tempfile::tempdir().unwrap();
    let store = project(root.path(), "p");
    let (id, _) = legacy_session(&store, "prompt");
    let locks = store.sessions_dir().join("locks");
    let _ = std::fs::remove_dir_all(&locks);

    assert_eq!(
        store.check_jsonl_migration(&id).unwrap(),
        MigrationResult::WouldImport
    );
    assert!(!store.sqlite_path().exists());
    assert!(!locks.exists());

    store.migrate_jsonl(&id).unwrap();
    assert_eq!(
        store.check_jsonl_migration(&id).unwrap(),
        MigrationResult::AlreadyImported
    );
}

#[test]
fn bulk_migration_covers_every_project_and_continues_past_failures() {
    let root = tempfile::tempdir().unwrap();
    let (one, two) = (project(root.path(), "one"), project(root.path(), "two"));
    let (good_one, _) = legacy_session(&one, "one prompt");
    let (good_two, _) = legacy_session(&two, "two prompt");
    std::fs::write(one.sessions_dir().join("broken.jsonl"), "not json\n").unwrap();
    let run = |dry_run| {
        let mut reports = Vec::new();
        let database = root.path().join("sessions.sqlite3");
        migrate_all_jsonl(&database, &root.path().join("sessions"), dry_run, |r| {
            reports.push((r.project_id, r.session_id.unwrap(), r.result.ok()))
        })
        .unwrap();
        reports.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
        reports
    };
    let expect = |result| {
        let mut reports = vec![
            ("one".to_owned(), "broken".to_owned(), None),
            ("one".to_owned(), good_one.clone(), Some(result)),
            ("two".to_owned(), good_two.clone(), Some(result)),
        ];
        reports.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
        reports
    };

    assert_eq!(run(true), expect(MigrationResult::WouldImport));
    assert!(!one.sqlite_path().exists());
    assert_eq!(run(false), expect(MigrationResult::Imported));
    assert_eq!(run(false), expect(MigrationResult::AlreadyImported));
    assert!(one.in_database(&good_one).unwrap());
    assert_eq!(prompts(&one), ["one prompt"]);
    assert_eq!(prompts(&two), ["two prompt"]);
}

#[test]
fn export_and_import_carry_history_and_labels_between_projects() {
    let root = tempfile::tempdir().unwrap();
    let (one, two) = (project(root.path(), "one"), project(root.path(), "two"));
    let mut log = SessionLog::create(&one).unwrap();
    let first = append(&mut log, "root");
    append(&mut log, "abandoned branch");
    log.set_head(first).unwrap();
    append(&mut log, "selected branch");
    let id = log.session_id().to_owned();
    drop(log);
    one.write_tag(&id, Some("label")).unwrap();
    one.write_archived(&id, true).unwrap();

    let directory = root.path().join("exported");
    let file = one.export_jsonl(&id, &directory).unwrap();
    assert!(one.export_jsonl(&id, &directory).is_err(), "no overwrite");
    assert_eq!(two.import_jsonl(&file).unwrap(), id);

    let records =
        |store: &ProjectSessions| serde_json::to_value(store.read_entries(&id).unwrap()).unwrap();
    assert_eq!(records(&two), records(&one));
    assert_eq!(two.read_tag(&id).unwrap().as_deref(), Some("label"));
    assert!(two.read_archived(&id).unwrap());
    assert!(matches!(
        two.import_jsonl(&file),
        Err(SessionError::MigrationConflict(_))
    ));
    // The export is itself a session file a strict reader accepts.
    let exported = aj_session::read_jsonl(&file).unwrap();
    assert_eq!(serde_json::to_value(exported).unwrap(), records(&one));
    assert_eq!(one.check_database().unwrap(), Some(Vec::new()));
}

/// An export names every entry's parent, and an import of the export
/// files the same threads from those links.
///
/// The expected links are noted as the session is appended to: what each
/// entry follows. The session has three main threads, two sub-agent runs
/// that interleave with them, a compaction and a meta entry filed late.
#[test]
fn an_export_links_every_entry_and_its_import_files_the_same_threads() {
    let root = tempfile::tempdir().unwrap();
    let (one, two) = (project(root.path(), "one"), project(root.path(), "two"));
    let context = || LogEntryKind::Context {
        context: aj_session::SessionContext {
            system_prompt: None,
            files: Vec::new(),
            skills: Vec::new(),
        },
    };
    let sub =
        |log: &mut SessionLog, n, text| log.append(AgentId::Sub(n), message(text)).unwrap().id;
    let mut log = SessionLog::create(&one).unwrap();
    let mut links: Vec<(String, Option<String>)> = Vec::new();
    let mut follows = |id: &String, before: Option<&String>| {
        links.push((id.clone(), before.cloned()));
        id.clone()
    };

    // A session's own entries name its first, and so does the first entry
    // of the main agent.
    let prompt = log.set_system_prompt("be brief".into()).unwrap().id;
    let prompt = follows(&prompt, None);
    let made_from = log.append(AgentId::Main, context()).unwrap().id;
    follows(&made_from, Some(&prompt));
    let model = LogEntryKind::ThinkingChange {
        level: "high".into(),
    };
    let model = follows(&log.append(AgentId::Main, model).unwrap().id, Some(&prompt));
    let u1 = follows(&append(&mut log, "one"), Some(&model));
    let a1 = follows(&add(&mut log, call("c1")), Some(&u1));
    let original_branch = log.current_branch_id().unwrap();
    // A sub-agent's run names the entry it started at, and goes on beside
    // the main agent's entries.
    let spawn = log.start_run(1, a1.clone(), message("look")).unwrap().id;
    let spawn = follows(&spawn, Some(&a1));
    let r1 = follows(&add(&mut log, result("c1", "done")), Some(&a1));
    let s1 = follows(&sub(&mut log, 1, "found"), Some(&spawn));
    // A meta entry filed later is passed over by the entry after it.
    let late = log.append(AgentId::Main, context()).unwrap().id;
    follows(&late, Some(&prompt));
    let u2 = follows(&append(&mut log, "two"), Some(&r1));
    let usage = aj_models::types::Usage::default();
    let compaction = log
        .append_compaction(
            AgentId::Main,
            "summary".into(),
            u2.clone(),
            vec![u1],
            9,
            Some(4),
            None,
            usage,
        )
        .unwrap()
        .id;
    let compaction = follows(&compaction, Some(&u2));
    let u3 = follows(&append(&mut log, "three"), Some(&compaction));
    // A branch names the entry it continues from. The run it shows goes
    // on from its own last entry, and a run started there names the
    // branch's entry.
    switch(&mut log, &r1);
    let b1 = follows(&append(&mut log, "instead"), Some(&r1));
    let more = log
        .bind_branch(original_branch)
        .unwrap()
        .append(AgentId::Sub(1), message("more"))
        .unwrap()
        .id;
    follows(&more, Some(&s1));
    let other = log.start_run(2, b1.clone(), message("check")).unwrap().id;
    follows(&other, Some(&b1));
    // The first thread goes on, and a branch starts over at the prompt.
    switch(&mut log, &u3);
    follows(&append(&mut log, "four"), Some(&u3));
    switch(&mut log, &prompt);
    follows(&append(&mut log, "restart"), Some(&prompt));
    let id = log.session_id().to_owned();
    drop(log);

    let file = one
        .export_jsonl(&id, &root.path().join("exported"))
        .unwrap();
    let exported = aj_session::read_jsonl(&file).unwrap();
    // What the compaction left is exported with it.
    let left = exported.iter().find_map(|entry| match &entry.entry {
        LogEntryKind::Compaction { tokens_after, .. } => Some(*tokens_after),
        _ => None,
    });
    assert_eq!(left, Some(Some(4)));
    let written = exported
        .iter()
        .map(|entry| (entry.id.clone(), entry.parent_id.clone()));
    assert_eq!(written.collect::<Vec<_>>(), links);

    let records =
        |store: &ProjectSessions| serde_json::to_value(store.read_entries(&id).unwrap()).unwrap();
    assert_eq!(two.import_jsonl(&file).unwrap(), id);
    assert_eq!(threads(&two, &id), threads(&one, &id));
    assert_eq!(
        threads(&one, &id).len(),
        5,
        "three main threads and two runs"
    );
    assert_eq!(records(&two), records(&one));
    let again = two.export_jsonl(&id, &root.path().join("again")).unwrap();
    assert_eq!(
        std::fs::read(&again).unwrap(),
        std::fs::read(&file).unwrap()
    );
}

#[test]
fn a_failed_commit_fuses_the_log_and_reopening_sees_only_committed_records() {
    let root = tempfile::tempdir().unwrap();
    let store = project(root.path(), "p");
    let mut log = SessionLog::create(&store).unwrap();
    append(&mut log, "committed");
    let (id, head) = (log.session_id().to_owned(), log.head().cloned());

    fail_sqlite_commits(&mut log);
    for _ in 0..2 {
        assert!(matches!(
            log.append(AgentId::Main, message("refused")),
            Err(SessionError::WriteFailed(_))
        ));
        assert_eq!((log.head(), log.last_seq()), (head.as_ref(), 1));
    }
    // Every later mutation refuses with that first failure.
    let first = log.write_failure();
    let refused = [
        log.set_head(head.clone().unwrap()),
        log.set_tag(Some("after-failure")),
        log.set_archived(true),
        log.set_turn(AgentId::Main, aj_session::TurnState::Idle),
        log.edit_input(
            AgentId::Main,
            aj_agent::queue::QueueEdit::FollowUp(&[UserContent::text("after-failure")]),
        )
        .map(drop),
    ];
    for result in refused {
        assert_eq!(result.unwrap_err().persistence_failure(), first.as_ref());
    }
    drop(log);
    let reopened = SessionLog::resume(&store, &id).unwrap();
    assert_eq!(reopened.last_seq(), 1);
    assert_eq!(
        reopened.turn(AgentId::Main),
        aj_session::TurnState::Interrupted
    );
    assert!(reopened.waiting(AgentId::Main).input().is_none());
    assert_eq!(store.read_tag(&id).unwrap(), None);
    assert!(!store.read_archived(&id).unwrap());
}

/// An append waits for another writer for the busy wait every write
/// has. A writer that holds the database longer refuses the append, which
/// writes nothing and leaves the log writable: the same append lands once
/// the database is free.
#[test]
fn an_append_waits_out_another_writer_and_a_busy_one_changes_nothing() {
    let root = tempfile::tempdir().unwrap();
    let store = project(root.path(), "p");
    let mut log = SessionLog::create(&store).unwrap();
    append(&mut log, "first");

    // Another process holds the shared database, as a bulk import does,
    // for less than the wait.
    let other = rusqlite::Connection::open(store.sqlite_path()).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    let held = std::time::Duration::from_millis(300);
    let release = std::thread::spawn(move || {
        std::thread::sleep(held);
        other.execute_batch("COMMIT").unwrap();
        other
    });
    let started = std::time::Instant::now();
    append(&mut log, "second");
    assert!(started.elapsed() >= held, "the append did not have to wait");
    let other = release.join().unwrap();

    // It holds on past the wait.
    log.set_busy_wait(std::time::Duration::from_millis(10))
        .unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    let head = log.head().cloned();
    let refused = log.append(AgentId::Main, message("third")).unwrap_err();
    assert!(refused.is_busy(), "{refused}");
    assert!(refused.persistence_failure().is_none(), "{refused}");
    assert!(log.write_failure().is_none());
    assert_eq!((log.head(), log.last_seq()), (head.as_ref(), 2));
    other.execute_batch("COMMIT").unwrap();

    let third = append(&mut log, "third");
    assert_eq!((log.head(), log.last_seq()), (Some(&third), 3));
    let id = log.session_id().to_owned();
    drop(log);
    assert_eq!(SessionLog::resume(&store, &id).unwrap().last_seq(), 3);
}

/// The first commit of a session creates it. One the database is too busy
/// to take leaves the session unstored and its waiting entries in place,
/// and the next try stores all of them.
#[test]
fn a_busy_first_commit_leaves_the_session_to_be_created_by_the_next() {
    let root = tempfile::tempdir().unwrap();
    let store = project(root.path(), "p");
    // The database exists, as it does once any session was stored.
    let mut earlier = SessionLog::create(&store).unwrap();
    append(&mut earlier, "earlier");
    drop(earlier);

    let mut log = SessionLog::create(&store).unwrap();
    log.set_system_prompt("prompt".into()).unwrap();
    log.set_busy_wait(std::time::Duration::from_millis(10))
        .unwrap();
    let other = rusqlite::Connection::open(store.sqlite_path()).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    let refused = log.append(AgentId::Main, message("first")).unwrap_err();
    assert!(refused.is_busy(), "{refused}");
    assert!(log.write_failure().is_none());
    assert!(!log.is_durable());
    assert_eq!((log.head(), log.len(), log.last_seq()), (None, 1, 0));
    other.execute_batch("COMMIT").unwrap();

    let first = append(&mut log, "first");
    assert!(log.is_durable());
    assert_eq!((log.head(), log.last_seq()), (Some(&first), 2));
    let id = log.session_id().to_owned();
    drop(log);
    let log = SessionLog::resume(&store, &id).unwrap();
    assert_eq!((log.head(), log.last_seq()), (Some(&first), 2));
}

#[test]
fn a_session_reopens_while_another_process_holds_the_write_lock() {
    let root = tempfile::tempdir().unwrap();
    let store = project(root.path(), "p");
    let mut log = SessionLog::create(&store).unwrap();
    append(&mut log, "first");
    let id = log.session_id().to_owned();
    drop(log);

    let other = rusqlite::Connection::open(store.sqlite_path()).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    let log = SessionLog::resume(&store, &id).unwrap();
    assert_eq!(log.last_seq(), 1);
    // The open read what waits, and that read waits for no write lock.
    assert!(log.waiting(AgentId::Main).is_empty());
    other.execute_batch("COMMIT").unwrap();
}

#[test]
fn an_empty_file_at_the_database_path_becomes_the_database() {
    let root = tempfile::tempdir().unwrap();
    let store = project(root.path(), "p");
    std::fs::File::create(store.sqlite_path()).unwrap();
    for text in ["first", "second"] {
        // The second session finds what the first left.
        let mut log = SessionLog::create(&store).unwrap();
        append(&mut log, text);
    }
    assert_eq!(store.list_sessions().unwrap().len(), 2);
}

/// A recorded task is in the store until its end is saved, and the save
/// swaps the record for the notification or changes nothing.
#[test]
fn a_task_record_is_replaced_by_its_notification_in_one_transaction() {
    use aj_agent::events::AgentId::Main;
    use aj_agent::message::{TaskNotification, TaskNotificationKind, TaskOutcome};
    use aj_session::TaskRecord;

    let root = tempfile::tempdir().unwrap();
    let store = project(root.path(), "p");
    let task = |id| TaskRecord {
        id,
        owner: Main,
        call_id: "call-1".into(),
        command: "make".into(),
        pid: 4242,
        process_start: 99,
        output_path: "/tmp/out.log".into(),
        exit_path: "/tmp/out.exit".into(),
        started_at: chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
    };
    let notice = AgentMessage::task_notification(TaskNotification::new(
        "make".into(),
        TaskNotificationKind::Bash,
        TaskOutcome::Succeeded,
        "exit 0".into(),
    ));

    // A session that is not stored has nowhere to record a task.
    let (journal, log) = journaled(SessionLog::create(&store).unwrap());
    let mut log = log.try_lock().unwrap();
    assert!(journal.start_task(&task(3)).is_err());
    assert_eq!(log.last_task_id().unwrap(), 0);

    append(&mut log, "prompt");
    let id = log.session_id().to_owned();
    journal.start_task(&task(3)).unwrap();
    assert_eq!(log.restore_tasks(AgentId::Main).unwrap(), vec![task(3)]);
    assert_eq!(log.last_task_id().unwrap(), 3);
    let again = journal.start_task(&task(3));
    assert!(again.is_err(), "an id records one task");

    // The notification cannot be saved, so the record is not removed either.
    store.refuse_sqlite_pending_writes();
    assert!(log.finish_task(3, Main, &notice).is_err());
    assert_eq!(log.restore_tasks(AgentId::Main).unwrap(), vec![task(3)]);
    store.allow_sqlite_pending_writes();
    assert!(
        log.waiting(AgentId::Main).is_empty(),
        "nothing waits for delivery"
    );

    // The record cannot be removed, so the notification is not saved either.
    store.refuse_sqlite_task_writes(false, true);
    assert!(log.finish_task(3, Main, &notice).is_err());
    assert!(log.waiting(AgentId::Main).is_empty());
    store.refuse_sqlite_task_writes(false, false);

    // The commit that removes the record is what makes the notification
    // wait for the agent, in this host and in the next.
    log.finish_task(3, Main, &notice).unwrap();
    assert!(log.restore_tasks(AgentId::Main).unwrap().is_empty());
    assert_eq!(
        waiting(&log, Main),
        [("notification", notice.id().to_owned())]
    );
    assert_eq!(log.waiting(Main).notifications(), 1);

    // A later process mints above every id this one used, recorded or not.
    assert_eq!(journal.allocate_task().unwrap(), 4);
    assert_eq!(journal.allocate_task().unwrap(), 5);
    store.refuse_sqlite_task_allocations(true);
    assert!(journal.allocate_task().is_err());
    assert_eq!(log.last_task_id().unwrap(), 5);
    store.refuse_sqlite_task_allocations(false);
    assert_eq!(journal.allocate_task().unwrap(), 6);

    journal.start_task(&task(8)).unwrap();
    let read = |log: &SessionLog| {
        let listed = store.task_records().unwrap();
        let listed: Vec<_> = listed.into_iter().map(|(_, _, task)| task).collect();
        assert_eq!(listed, vec![task(8)]);
        assert_eq!(log.restore_tasks(AgentId::Main).unwrap(), vec![task(8)]);
    };
    read(&log);

    drop(log);
    drop(journal);
    let log = SessionLog::resume(&store, &id).unwrap();
    assert_eq!(log.last_task_id().unwrap(), 8);
    read(&log);
    assert_eq!(
        waiting(&log, Main),
        [("notification", notice.id().to_owned())]
    );
    let (reopened, _) = journaled(log);
    assert_eq!(reopened.allocate_task().unwrap(), 9);
    assert_eq!(reopened.allocate_task().unwrap(), 10);
    drop(reopened);
    let (again, _) = journaled(SessionLog::resume(&store, &id).unwrap());
    assert_eq!(
        again.allocate_task().unwrap(),
        11,
        "allocation-only ids survive reopening"
    );
}

#[test]
fn pending_work_is_retired_only_by_the_append_that_delivers_it() {
    use aj_agent::events::AgentId::Main;
    use aj_agent::message::{TaskNotification, TaskNotificationKind, TaskOutcome};
    use aj_agent::queue::{PendingKind, QueueEdit, Waiting, WaitingKind};

    let root = tempfile::tempdir().unwrap();
    let store = project(root.path(), "p");
    let mut log = SessionLog::create(&store).unwrap();
    let prompt = append(&mut log, "prompt");
    let id = log.session_id().to_owned();

    // The session accepts a pending input and a finished task's notification.
    follow_up(&mut log, Main, "queued");
    let notice = AgentMessage::task_notification(TaskNotification::new(
        "make".into(),
        TaskNotificationKind::Bash,
        TaskOutcome::Succeeded,
        "exit 0".into(),
    ));
    // The task has no record, so only its notification is saved.
    log.finish_task(1, Main, &notice).unwrap();
    // A sub-agent's pending input is saved with the sub-agent's own
    // thread, so it is not the main agent's to deliver.
    let settings = aj_agent::events::AgentSettings {
        context_window: 0,
        provider: "p".into(),
        model_id: "m".into(),
        thinking: "off".into(),
        thinking_display: String::new(),
        speed: "default".into(),
        verbosity: "default".into(),
    };
    log.append_subagent_spawn(
        1,
        prompt.clone(),
        "task",
        "agent",
        None,
        true,
        &settings,
        false,
    )
    .unwrap();
    let sub = aj_agent::events::AgentId::Sub(1);
    follow_up(&mut log, sub, "for the sub-agent");

    // A drain reads the input, but the append of its message never
    // commits. The input still waits, here and in the store.
    let follow_ups = WaitingKind::Input(PendingKind::FollowUp);
    let drained = log.next_waiting(Main, follow_ups).expect("it waits");
    let before = waiting(&log, Main);
    assert_eq!(before.len(), 2, "{before:?}");
    fail_sqlite_commits(&mut log);
    let entry = LogEntryKind::Message { message: drained };
    assert!(log.append(AgentId::Main, entry).is_err());
    assert_eq!(waiting(&log, Main), before, "a refused commit took nothing");
    drop(log);

    // A new process finds both by opening the session, delivers them, and
    // they are gone for good.
    let mut log = SessionLog::resume(&store, &id).unwrap();
    assert_eq!(waiting(&log, Main), before);
    // The sub-agent's is found on the sub-agent's thread.
    let left = log.sub_agents_with_work().unwrap();
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!(left[0].agent_id, 1);
    assert_eq!(input_texts(&log, sub), ["for the sub-agent"]);
    let (_, queued) = log.waiting(Main).input().expect("the input waits");
    assert_eq!(queued.text(), "queued");
    for kind in [WaitingKind::TaskNotification, follow_ups] {
        let message = log.next_waiting(Main, kind).expect("it waits");
        if kind == WaitingKind::TaskNotification {
            assert_eq!(message.id(), notice.id());
        }
        let entry = LogEntryKind::Message { message };
        log.append(AgentId::Main, entry).unwrap();
        assert!(log.next_waiting(Main, kind).is_none(), "delivered once");
    }
    assert!(log.waiting(Main).is_empty());
    assert_eq!(log.last_seq(), 4);
    // A save that lost the race with delivery does not bring the work back.
    log.save_task_notification(Main, &notice).unwrap();
    assert!(log.waiting(Main).is_empty());
    // A withdrawn message is forgotten.
    follow_up(&mut log, Main, "no");
    let withdrawn = log.edit_input(Main, QueueEdit::Withdraw).unwrap();
    assert_eq!(withdrawn.as_deref(), Some("no"));
    assert!(log.waiting(Main).is_empty());
    drop(log);
    let mut log = SessionLog::resume(&store, &id).unwrap();
    assert!(log.waiting(Main).is_empty(), "the store holds none either");
    assert!(matches!(
        log.waiting(sub).iter().next(),
        Some(Waiting::Input(PendingKind::FollowUp, _))
    ));

    // Pending work stays with the branch it was accepted on.
    follow_up(&mut log, Main, "for this branch");
    let tip = log.head().cloned().unwrap();
    log.set_head(prompt).unwrap();
    assert!(
        log.waiting(Main).is_empty(),
        "an earlier entry is not the branch"
    );
    let other = append(&mut log, "another branch");
    assert!(log.waiting(Main).is_empty());
    log.set_head(tip.clone()).unwrap();
    assert_eq!(input_texts(&log, Main), ["for this branch"]);
    // What waits does not decide where a reopen lands. The session
    // reopens on the branch last written to, and the other branch's
    // pending work is found by going there.
    drop(log);
    let mut log = SessionLog::resume(&store, &id).unwrap();
    assert_eq!(log.head(), Some(&other));
    assert!(log.waiting(Main).is_empty());
    log.set_head(tip).unwrap();
    assert_eq!(input_texts(&log, Main), ["for this branch"]);
}

#[test]
fn concurrent_first_use_never_exposes_a_partly_initialized_database() {
    let root = tempfile::tempdir().unwrap();
    let barrier = std::sync::Barrier::new(8);
    std::thread::scope(|scope| {
        for worker in 0..8 {
            let (root, barrier) = (root.path(), &barrier);
            scope.spawn(move || {
                let store = project(root, "p");
                barrier.wait();
                if worker < 4 {
                    append(&mut SessionLog::create(&store).unwrap(), "prompt");
                }
                store.list_sessions().unwrap();
            });
        }
    });
    assert_eq!(project(root.path(), "p").list_sessions().unwrap().len(), 4);
}

/// What a host reads from the store for a client that attaches to `log`
/// without a cursor: where its view starts, and the recent tail of the
/// selected branch.
fn tail_block(log: &SessionLog) -> (aj_session::ViewStart, aj_session::Entries) {
    let block = log.client_read().block(None).unwrap();
    (
        block.start.expect("a block that starts afresh"),
        block.entries,
    )
}

/// Of a long session a host reads the model context and little else, and
/// a client's fresh block starts at a recent turn and holds the tail.
#[test]
fn a_long_session_reopens_partially() {
    let root = tempfile::tempdir().unwrap();
    let store = project(root.path(), "p");
    let mut log = SessionLog::create(&store).unwrap();
    let mut turn_starts = Vec::new();
    for turn in 0..300 {
        turn_starts.push(tool_turn(&mut log, turn));
        if turn == 250 {
            log.append_compaction(
                AgentId::Main,
                "summary".into(),
                turn_starts[100].clone(),
                vec![turn_starts[3].clone()],
                1000,
                None,
                None,
                Default::default(),
            )
            .unwrap();
        }
    }
    let id = log.session_id().to_owned();
    // A branch from before the compaction, whose context reaches turn 0.
    let early = turn_starts[50].clone();
    let last = log.last_seq();
    drop(log);

    let log = SessionLog::resume(&store, &id).unwrap();
    let snapshot = log.branch(AgentId::Main).unwrap();
    // The compaction keeps from turn 100, further back than the display
    // tail. Of the first hundred turns the read holds the prompt the
    // compaction kept and the last call. The rest stays in the store.
    assert!(last - aj_session::DISPLAY_TAIL > 301);
    assert_eq!(snapshot.window_start(), 301);
    assert_eq!(u64::try_from(snapshot.held()).unwrap(), last - 300 + 1 + 1);
    let stats = log.stats().unwrap();
    assert_eq!(stats.tool_results, 300, "the whole session is counted");

    // The client's block starts at the display tail, after the start of
    // the model context here.
    let (start, _) = tail_block(&log);
    assert_eq!(start.from, start.shown_from);
    assert!(snapshot.window_start() < start.shown_from && start.shown_from < last);
    assert_eq!(u64::try_from(log.all().len()).ok(), Some(log.last_seq()));
    drop(log);

    // A branch switch reads the target branch from the store: its fifty
    // turns for the early one, whatever was read of the selected one.
    let mut log = SessionLog::resume(&store, &id).unwrap();
    let head = log.head().unwrap().clone();
    let selected = context(&log, &head);
    let read = log.branch_read_at(&early).unwrap();
    let read = read.expect("the early entry is stored").read().unwrap();
    // Turns 0 to 49 and the prompt of turn 50. The compaction is on the
    // branch that was left.
    assert_eq!(read.held(), 50 * 3 + 1);
    assert_eq!(read.window_start(), 1);
    // Reading a branch moves nothing.
    assert_eq!(log.head(), Some(&head));
    log.set_head(early.clone()).unwrap();
    let expected: Vec<String> = (0..50)
        .flat_map(turn_lines)
        .chain(["user: prompt 50".to_owned()])
        .collect();
    assert_eq!(context(&log, &early), expected);

    // A read holds what the session held when it was planned, whatever
    // is committed before it runs.
    let stale = log.branch_read_at(&head).unwrap().expect("left behind");
    let whole = log.whole();
    let meanwhile = append(&mut log, "meanwhile");
    let now = log.branch(AgentId::Main).unwrap();
    assert!(now.contains(&meanwhile));
    assert!(log.all().contains(&meanwhile));
    assert!(!whole.read().unwrap().contains(&meanwhile));
    let stale = stale.read().unwrap();
    assert!(!stale.contains(&meanwhile));
    let stale = stale.linearize(&head, AgentId::Main).agent_messages();
    assert_eq!(stale.len(), selected.len());
}

/// A client is given the recent tail of a long session and then pages of
/// earlier history, each ending where the one before started.
#[test]
fn a_block_and_its_pages_reach_back_to_the_first_entry() {
    let root = tempfile::tempdir().unwrap();
    let store = project(root.path(), "p");
    let id = a_long_compacted_session(&store);
    let log = SessionLog::resume(&store, &id).unwrap();
    let last = log.last_seq();
    let read = log.client_read();
    let block = read.block(None).unwrap();
    let start = block.start.expect("a block without a cursor starts afresh");
    // The block starts at the display tail. The compaction kept from
    // further back, and that range is model context, which is not sent.
    assert_eq!(start.from, start.shown_from);
    assert!(301 < start.shown_from && start.shown_from < last);
    assert_eq!(block.last_seq, last);
    let given = u64::try_from(block.entries.entries.len()).unwrap();
    // Before the tail the block holds the main agent's last response.
    assert_eq!(
        given,
        last - start.shown_from + 1 + 1,
        "the tail and a call"
    );

    let mut before = start.shown_from;
    let mut pages = 0;
    while before > 1 {
        let page = read.page(AgentId::Main, before, 150).unwrap();
        assert_eq!(page.end, before);
        assert!(page.start < before);
        (before, pages) = (page.start, pages + 1);
    }
    assert!(pages > 2, "the history took {pages} pages");
}

/// A fresh block of a long branch that was never compacted holds about a
/// display tail of entries, not the branch. A sub-agent's run that
/// reaches into the tail from far back adds what its box and its
/// transcript there are made from, not the run.
#[test]
fn a_fresh_block_of_a_long_uncompacted_branch_holds_a_display_tail() {
    for helper in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let store = project(root.path(), "p");
        let id = sessions::a_long_uncompacted_session(&store, helper);
        let log = SessionLog::resume(&store, &id).unwrap();
        let last = log.last_seq();
        assert!(last >= 5_000);
        let block = log.client_read().block(None).unwrap();
        let start = block.start.clone().expect("a block that starts afresh");
        let given = u64::try_from(block.entries.entries.len()).unwrap();
        assert_eq!(start.from, start.shown_from, "the block starts at the tail");
        let tail = last - start.shown_from + 1;
        assert!(tail >= aj_session::DISPLAY_TAIL && tail < aj_session::DISPLAY_TAIL + 10);
        assert!(given < tail + 10, "{given} entries for a tail of {tail}");
    }
}

/// A client that offers its position is given the entries after it and
/// nothing else.
#[test]
fn a_client_with_a_position_is_given_only_what_follows_it() {
    let root = tempfile::tempdir().unwrap();
    let store = project(root.path(), "p");
    let mut log = SessionLog::create(&store).unwrap();
    tool_turn(&mut log, 0);
    let parent = log.head().cloned().unwrap();
    // A sub-agent's run that is going on when the first client attaches.
    log.start_run(1, parent, message("child task")).unwrap();

    let first = log.client_read().block(None).unwrap();
    let position = first.last_seq;

    let child = LogEntryKind::Message {
        message: AgentMessage::wire(call("child-call")),
    };
    log.append(AgentId::Sub(1), child).unwrap();
    let conclusion = aj_agent::events::SubAgentConclusion::Completed;
    log.append_subagent_end(1, conclusion, "done", None)
        .unwrap();
    tool_turn(&mut log, 1);

    let read = log.client_read();
    let rest = read.block(Some(position)).unwrap();
    assert!(
        rest.start.is_none(),
        "a block from a position starts nowhere"
    );
    let seqs: Vec<u64> = rest.entries.entries.iter().map(|e| e.seq).collect();
    let after: Vec<u64> = (position + 1..=log.last_seq()).collect();
    assert_eq!(seqs, after, "exactly the entries after the position");
    // Nothing is left to give.
    let nothing = read.block(Some(log.last_seq())).unwrap();
    assert!(nothing.entries.entries.is_empty());
}

/// A transcript and what the model is to be given for it: branch heads with
/// the context each has, the reopened session's own head first.
type Scenario = fn(&mut SessionLog) -> Vec<(String, Vec<String>)>;

/// Only what the model said and was told is context: not a tool's nested
/// activity, and not a sub-agent's thread.
fn a_short_session(log: &mut SessionLog) -> Vec<(String, Vec<String>)> {
    tool_turn(log, 0);
    let parent = log.head().cloned().unwrap();
    for message in [call("nested"), result("nested", "inner")] {
        let message = AgentMessage::tool_activity("cell".into(), message);
        let entry = LogEntryKind::Message { message };
        log.append(AgentId::Main, entry).unwrap();
    }
    log.start_run(1, parent, message("child")).unwrap();
    tool_turn(log, 1);
    let head = append(log, "thanks");
    let turns = [turn_lines(0), turn_lines(1)].concat();
    vec![(head, [turns, vec!["user: thanks".into()]].concat())]
}

/// Without a compaction the context is the whole branch, however long, and
/// a branch forked early has its own.
fn a_long_session_with_a_fork(log: &mut SessionLog) -> Vec<(String, Vec<String>)> {
    let mut fork = String::new();
    for turn in 0..300 {
        tool_turn(log, turn);
        if turn == 50 {
            fork = log.head().cloned().unwrap();
        }
    }
    let tip = log.head().cloned().unwrap();
    log.set_head(fork).unwrap();
    let branch = append(log, "branch prompt");
    log.set_head(tip).unwrap();
    let head = append(log, "main prompt");
    let turns = |turns: std::ops::Range<usize>| turns.flat_map(turn_lines).collect::<Vec<_>>();
    vec![
        (
            head,
            [turns(0..300), vec!["user: main prompt".into()]].concat(),
        ),
        (
            branch,
            [turns(0..51), vec!["user: branch prompt".into()]].concat(),
        ),
    ]
}

/// A compaction replaces what precedes its first kept entry with the users
/// it retained and its summary. A branch from before it is not compacted,
/// and one from after it shares it.
fn a_session_compacted_long_ago(log: &mut SessionLog) -> Vec<(String, Vec<String>)> {
    let mut prompts = Vec::new();
    let mut later = String::new();
    for turn in 0..300 {
        prompts.push(tool_turn(log, turn));
        if turn == 250 {
            let (kept, retained) = (prompts[100].clone(), vec![prompts[3].clone()]);
            let usage = Default::default();
            log.append_compaction(
                AgentId::Main,
                "SUMMARY".into(),
                kept,
                retained,
                1,
                None,
                None,
                usage,
            )
            .unwrap();
        }
        if turn == 260 {
            later = log.head().cloned().unwrap();
        }
    }
    let head = log.head().cloned().unwrap();
    let turns = |turns: std::ops::Range<usize>| turns.flat_map(turn_lines).collect::<Vec<_>>();
    let compacted = |end| {
        let summary = ["retained:", "user: prompt 3", "summary"].map(String::from);
        [summary.to_vec(), turns(100..end)].concat()
    };
    vec![
        (head, compacted(300)),
        (later, compacted(261)),
        (
            prompts[50].clone(),
            [turns(0..50), vec!["user: prompt 50".into()]].concat(),
        ),
    ]
}

/// The model context read back from a store is the one the transcript
/// defines, for every branch, also of a session resumed from its JSONL file.
#[test]
fn the_model_context_read_back_is_what_the_transcript_says() {
    let scenarios: [Scenario; 3] = [
        a_short_session,
        a_long_session_with_a_fork,
        a_session_compacted_long_ago,
    ];
    for (scenario, jsonl) in scenarios
        .iter()
        .flat_map(|scenario| [(scenario, false), (scenario, true)])
    {
        let root = tempfile::tempdir().unwrap();
        let store = project(root.path(), "p");
        let mut expected = Vec::new();
        let mut write = |log: &mut SessionLog| {
            expected = scenario(log);
            for (head, lines) in &expected {
                assert!(&context(log, head) == lines, "the expectation is wrong");
            }
        };
        let id = if jsonl {
            jsonl_session(&store, write).0
        } else {
            let mut log = SessionLog::create(&store).unwrap();
            write(&mut log);
            log.session_id().to_owned()
        };

        let log = SessionLog::resume(&store, &id).unwrap();
        assert_eq!(log.head(), Some(&expected[0].0));
        for (index, (head, lines)) in expected.iter().enumerate() {
            let read_back = context(&log, head);
            let first_difference = read_back.iter().zip(lines).position(|(a, b)| a != b);
            assert!(
                &read_back == lines,
                "jsonl={jsonl} branch {index}: {} lines for {}, first \
                 difference at {first_difference:?}",
                read_back.len(),
                lines.len(),
            );
        }
    }
}

/// What a host reads for the main agent on a draft is the stored branch up
/// to the entry the draft continues from, then the draft's entries: its
/// transcript, and the settings, goal and environment at its head. The
/// branch reads the same once the draft is stored, and after a reopen.
#[test]
fn a_draft_reads_as_the_stored_branch_then_its_entries() {
    use aj_agent::goal::GoalStatus;
    use aj_session::GoalRecord;

    let root = tempfile::tempdir().unwrap();
    let store = project(root.path(), "p");
    let mut log = SessionLog::create(&store).unwrap();
    log.set_system_prompt("system".into()).unwrap();
    let env =
        |value: &str| std::collections::BTreeMap::from([("KEY".to_owned(), value.to_owned())]);
    let goal = |objective: &str| GoalRecord {
        id: "goal".into(),
        objective: objective.into(),
        status: GoalStatus::Paused,
        token_budget: None,
    };
    // What the session's own draft reads as, before anything is stored.
    log.append(AgentId::Main, LogEntryKind::EnvChange { env: env("first") })
        .unwrap();
    log.append(
        AgentId::Main,
        LogEntryKind::ModelChange {
            provider: "provider".into(),
            model_id: "first".into(),
            context_window: 1000,
        },
    )
    .unwrap();
    let state = log.state().unwrap();
    let head = log.head().cloned().unwrap();
    assert!(!log.is_durable());
    assert_eq!(state.session_env(), Some(&env("first")));
    let model = |read: &aj_session::LogSnapshot, head: &String| {
        read.linearize(head, AgentId::Main)
            .settings()
            .model
            .map(|(_, model)| model)
    };
    assert_eq!(model(&state, &head).as_deref(), Some("first"));
    assert!(context(&log, &head).is_empty());

    // A branch with a compaction behind its fork point, which sits
    // between a tool call and its result.
    let mut prompts = Vec::new();
    for turn in 0..40 {
        prompts.push(tool_turn(&mut log, turn));
    }
    let (kept, retained) = (prompts[30].clone(), vec![prompts[2].clone()]);
    log.append_compaction(
        AgentId::Main,
        "SUMMARY".into(),
        kept,
        retained,
        1,
        None,
        None,
        Default::default(),
    )
    .unwrap();
    log.append(
        AgentId::Main,
        LogEntryKind::GoalChange {
            goal: Some(goal("stored")),
        },
    )
    .unwrap();
    append(&mut log, "prompt 40");
    let fork = add(&mut log, call("open"));
    add(&mut log, result("open", "left behind"));
    tool_turn(&mut log, 41);
    let stored = log.last_seq();

    log.set_head(fork.clone()).unwrap();
    assert!(log.is_draft());
    let before_fork: Vec<String> = ["retained:", "user: prompt 2", "summary"]
        .into_iter()
        .map(String::from)
        .chain((30..40).flat_map(turn_lines))
        .chain(["user: prompt 40".to_owned(), "call open".to_owned()])
        .collect();
    assert_eq!(context(&log, &fork), before_fork, "an empty draft");
    let empty = log.state().unwrap();
    assert_eq!(empty.session_env(), Some(&env("first")));
    assert_eq!(empty.goal_at(&fork), Some(goal("stored")));

    // What a head switch appends joins the draft, work included.
    log.in_draft(|log| {
        log.append(
            AgentId::Main,
            LogEntryKind::Message {
                message: AgentMessage::wire(result("open", "interrupted")),
            },
        )?;
        log.append(
            AgentId::Main,
            LogEntryKind::GoalChange {
                goal: Some(goal("drafted")),
            },
        )?;
        log.append(
            AgentId::Main,
            LogEntryKind::EnvChange {
                env: env("drafted"),
            },
        )?;
        log.append(
            AgentId::Main,
            LogEntryKind::ModelChange {
                provider: "provider".into(),
                model_id: "drafted".into(),
                context_window: 1000,
            },
        )
    })
    .unwrap();
    assert!(log.is_draft());
    assert_eq!(log.last_seq(), stored, "the draft stored something");
    let on_draft: Vec<String> = [before_fork, vec!["result open: interrupted".to_owned()]].concat();
    // Everything a host reads at the head, three ways: the read for the
    // agent, the read of the state alone and the whole session.
    let read = |log: &SessionLog| {
        let branch = log.branch(AgentId::Main).unwrap();
        let state = log.state().unwrap();
        let whole = log.all();
        let head = log.head().unwrap();
        let of = |read: &aj_session::LogSnapshot| {
            (
                model(read, head),
                read.goal_at(head),
                read.session_env().cloned(),
            )
        };
        assert_eq!(of(&branch), of(&state));
        assert_eq!(of(&branch), of(&whole));
        let usage = format!("{:?}", branch.usage_reported(AgentId::Main));
        assert_eq!(usage, format!("{:?}", whole.usage_reported(AgentId::Main)));
        (context(log, head), of(&branch), usage)
    };
    let drafted = read(&log);
    assert_eq!(drafted.0, on_draft);
    let state = (
        Some("drafted".to_owned()),
        Some(goal("drafted")),
        Some(env("drafted")),
    );
    assert_eq!(drafted.1, state);

    // The draft is stored by its first message. The branch then reads as
    // it did, with the message after it, here and reopened.
    let first = append(&mut log, "first on the branch");
    assert!(!log.is_draft());
    let created = [on_draft, vec!["user: first on the branch".to_owned()]].concat();
    let id = log.session_id().to_owned();
    for reopened in [false, true] {
        if reopened {
            log = SessionLog::resume(&store, &id).unwrap();
        }
        assert_eq!(log.head(), Some(&first));
        let stored = read(&log);
        assert_eq!(stored.0, created, "reopened={reopened}");
        assert_eq!((&stored.1, &stored.2), (&drafted.1, &drafted.2));
    }
}

/// A host reads part of a session for its agents. Everything read through
/// it is what the whole session says: the model context and the state at
/// the head, and the same again after a switch to another branch.
#[test]
fn a_partly_held_session_reads_like_the_whole_one() {
    use aj_session::LogSnapshot;

    fn same(what: &str, held: Vec<String>, whole: Vec<String>) {
        let differs = held.iter().zip(&whole).position(|(a, b)| a != b);
        let at = differs.map(|at| (&held[at], &whole[at]));
        let lengths = (held.len(), whole.len());
        assert!(
            held == whole,
            "{what}: {lengths:?}, first difference {at:#?}"
        );
    }
    /// Compare what the model reads of the selected branch through what a
    /// host reads of the branch for its agents. Returns how many entries
    /// the host's read and the whole session hold.
    fn compare(seed: u64, log: &SessionLog, whole: &LogSnapshot) -> (usize, usize) {
        let held = &log.branch(AgentId::Main).unwrap();
        let head = whole.head().unwrap();
        assert_eq!(held.head(), Some(head));
        let context = |log: &LogSnapshot, agent: AgentId| {
            let branch = log.agent_branch(agent).expect("the agent has a thread");
            // A synthesized message has a fresh id on every read.
            let messages = branch.agent_messages();
            let wire = messages
                .iter()
                .map(|m| m.to_projected_wire(TaskNotification::as_stored));
            let store = format!("{:?}", branch.code_mode_store());
            let wire = wire.map(|message| format!("{message:?}"));
            wire.chain([store]).collect::<Vec<_>>()
        };
        let main = AgentId::Main;
        same(
            &format!("{seed} context"),
            context(held, main),
            context(whole, main),
        );
        // The state at the head, from the full read and from the read
        // of the state alone.
        let state = &log.state().unwrap();
        for read in [held, state] {
            assert_eq!(
                read.linearize(head, AgentId::Main).settings(),
                whole.linearize(head, AgentId::Main).settings(),
                "{seed}"
            );
            assert_eq!(read.goal_at(head), whole.goal_at(head), "{seed}");
            assert_eq!(read.session_env(), whole.session_env(), "{seed}");
        }
        assert_eq!(
            format!("{:?}", held.usage_reported(main)),
            format!("{:?}", whole.usage_reported(main)),
            "{seed}"
        );
        // Each sub-agent of the branch, as a host reads its runs.
        for n in log.sub_agent_ids() {
            let sub = AgentId::Sub(n);
            let runs = log.branch(sub).unwrap();
            assert_eq!(
                runs.agent_branch(sub).is_some(),
                whole.agent_branch(sub).is_some(),
                "{seed} sub-agent {n}"
            );
            if whole.agent_branch(sub).is_none() {
                continue;
            }
            let what = format!("{seed} sub-agent {n}");
            same(&what, context(&runs, sub), context(whole, sub));
            assert_eq!(
                format!("{:?}", runs.usage_reported(sub)),
                format!("{:?}", whole.usage_reported(sub)),
                "{what}"
            );
        }
        // A client's block starts where the client shows from, wherever
        // the model context starts.
        let (start, _) = tail_block(log);
        assert_eq!(start.from, start.shown_from, "{seed}");
        (held.held(), whole.held())
    }

    /// The next compaction of the selected branch keeps and summarizes
    /// the same messages. It chooses among every message the user sent,
    /// which a host reads when one is planned. Returns whether there was
    /// something to compact and whether a message from before the model
    /// context was kept.
    fn plan(seed: u64, held: &SessionLog, whole: &LogSnapshot) -> (bool, bool) {
        let window = held.branch(AgentId::Main).unwrap().window_start();
        let read = held.branch_read(AgentId::Main).with_user_messages();
        let held = read.read().unwrap();
        let head = whole.head().unwrap();
        let plan = |log: &LogSnapshot| {
            let branch = log.linearize(head, AgentId::Main);
            let plan = aj_session::prepare_compaction(&branch, 300, TaskNotification::as_stored);
            plan.map(|plan| {
                let summarized = format!("{:?}", plan.messages_to_summarize);
                (
                    plan.first_kept_entry_id,
                    plan.retained_user_entry_ids,
                    summarized,
                )
            })
        };
        let planned = plan(whole);
        assert_eq!(plan(&held), planned, "{seed}");
        let position = |id: &String| whole.entries_in_order().iter().position(|e| e.id == *id);
        let kept = planned.iter().flat_map(|(_, kept, _)| kept);
        let early = kept
            .filter_map(position)
            .any(|at| u64::try_from(at).unwrap() + 1 < window);
        (planned.is_some(), early)
    }

    let (mut partial, mut planned, mut early) = (0, 0, 0);
    for seed in 1..=4 {
        let root = tempfile::tempdir().unwrap();
        let store = project(root.path(), "p");
        let mut log = SessionLog::create(&store).unwrap();
        log.set_system_prompt("system".into()).unwrap();
        let left = a_generated_session(&mut log, seed);
        let id = log.session_id().to_owned();
        // What the log that appended it reads back is the whole session.
        let written = log.all();
        assert_eq!(u64::try_from(written.len()).ok(), Some(log.last_seq()));
        drop(log);

        let mut held = SessionLog::resume(&store, &id).unwrap();
        let before = held.all();
        assert_eq!(
            serde_json::to_value(before.entries_in_order()).unwrap(),
            serde_json::to_value(written.entries_in_order()).unwrap(),
        );
        let (some, all) = compare(seed, &held, &before);
        assert_eq!(all, before.len());
        partial += usize::from(some * 2 < all);
        let (some, kept_early) = plan(seed, &held, &before);
        planned += usize::from(some);
        early += usize::from(kept_early);

        if let Some(head) = left.last() {
            held.set_head(head.clone()).unwrap();
            let whole = held.all();
            compare(seed, &held, &whole);
            let (some, kept_early) = plan(seed, &held, &whole);
            planned += usize::from(some);
            early += usize::from(kept_early);
        }
    }
    assert!(partial >= 3, "only {partial} sessions were read in part");
    // The plans compared were of something, and some kept a message from
    // before the model context.
    assert!(
        planned >= 4,
        "only {planned} branches had something to compact"
    );
    assert!(
        early >= 2,
        "only {early} plans kept a message from before the window"
    );
}

/// Nothing stores which thread a session is on. A reopen lands on
/// the main thread last appended to, also when a sub-agent wrote
/// the session's last entry.
#[test]
fn a_reopen_lands_on_the_main_thread_last_written() {
    let root = tempfile::tempdir().unwrap();
    let store = project(root.path(), "p");
    let mut log = SessionLog::create(&store).unwrap();
    let a = append(&mut log, "a");
    let b = append(&mut log, "b");
    let settings = aj_agent::events::AgentSettings {
        context_window: 0,
        provider: "p".into(),
        model_id: "m".into(),
        thinking: "off".into(),
        thinking_display: String::new(),
        speed: "default".into(),
        verbosity: "default".into(),
    };
    log.append_subagent_spawn(1, b, "task", "agent", None, true, &settings, false)
        .unwrap();
    log.set_head(a).unwrap();
    let last = append(&mut log, "a branch");
    // The session's last entry is a sub-agent's.
    log.append_subagent_spawn(
        2,
        last.clone(),
        "task",
        "agent",
        None,
        true,
        &settings,
        false,
    )
    .unwrap();
    let id = log.session_id().to_owned();
    drop(log);
    let log = SessionLog::resume(&store, &id).unwrap();
    assert_eq!(log.head(), Some(&last));
}

/// A task notification that waits on a thread the user has left does not
/// decide where a reopen lands: that is the thread last appended to. The
/// notification stays stored on its own thread and is delivered there.
#[test]
fn a_notification_on_a_left_thread_does_not_move_where_a_reopen_lands() {
    use aj_agent::events::AgentId::Main;
    use aj_agent::message::{TaskNotification, TaskNotificationKind, TaskOutcome};
    use aj_agent::queue::WaitingKind;

    let root = tempfile::tempdir().unwrap();
    let store = project(root.path(), "p");
    let mut log = SessionLog::create(&store).unwrap();
    let a = append(&mut log, "a");
    let left = append(&mut log, "left");
    let id = log.session_id().to_owned();
    log.set_head(a).unwrap();
    let last = append(&mut log, "a branch");
    // The notification is filed on the thread the user left, after the
    // last entry was appended to the other one.
    switch(&mut log, &left);
    let notice = AgentMessage::task_notification(TaskNotification::new(
        "make".into(),
        TaskNotificationKind::Bash,
        TaskOutcome::Succeeded,
        "exit 0".into(),
    ));
    log.save_task_notification(Main, &notice).unwrap();
    let waits = [("notification", notice.id().to_owned())];
    assert_eq!(waiting(&log, Main), waits);
    drop(log);

    let mut log = SessionLog::resume(&store, &id).unwrap();
    assert_eq!(log.head(), Some(&last));
    assert!(waiting(&log, Main).is_empty());

    // Back on its thread it waits for the agent, and the message a turn
    // takes it as is appended there.
    switch(&mut log, &left);
    assert_eq!(waiting(&log, Main), waits);
    let message = log.next_waiting(Main, WaitingKind::TaskNotification);
    let message = message.expect("the notification waits");
    let delivered = log.append(Main, LogEntryKind::Message { message });
    assert_eq!(delivered.unwrap().id, notice.id());
    assert!(waiting(&log, Main).is_empty());
    assert_eq!(
        threads(&store, &id)[0].2.last(),
        Some(&notice.id().to_owned())
    );
}

/// SQLite replays a write-ahead log into the database that carries its
/// name, so a database is not created beside one that lost its own.
#[test]
fn a_database_is_not_created_beside_another_ones_log() {
    let root = tempfile::tempdir().unwrap();
    let store = project(root.path(), "p");
    let mut log = SessionLog::create(&store).unwrap();
    append(&mut log, "old database");
    let wal = std::path::PathBuf::from(format!("{}-wal", store.sqlite_path().display()));
    // The database is moved aside while a process still has it open.
    let aside = root.path().join("aside.sqlite3");
    std::fs::rename(store.sqlite_path(), &aside).unwrap();
    assert!(wal.exists());

    let mut new = SessionLog::create(&store).unwrap();
    let error = new
        .append(AgentId::Main, message("new database"))
        .unwrap_err();
    assert!(error.to_string().contains("-wal"), "{error}");
    assert!(!store.sqlite_path().exists());
}

/// Read connections are kept between reads, but only for the database file
/// they were opened on. A database that was removed or replaced at its path
/// is not answered from an old connection.
#[test]
fn a_reader_answers_from_the_database_now_at_its_path() {
    let root = tempfile::tempdir().unwrap();
    let store = project(root.path(), "p");
    let listed = |store: &ProjectSessions| -> Vec<String> {
        let sessions = store.list_sessions().unwrap();
        sessions.into_iter().map(|s| s.session_id).collect()
    };
    let remove_database = || {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(root.path().join(format!("sessions.sqlite3{suffix}")));
        }
    };

    let mut first = SessionLog::create(&store).unwrap();
    append(&mut first, "first");
    let first = first.session_id().to_owned();
    for _ in 0..3 {
        assert_eq!(listed(&store), std::slice::from_ref(&first));
    }

    // Replaced with no read in between, so a connection to the old file
    // is still idle when the next reader comes.
    remove_database();
    let mut second = SessionLog::create(&store).unwrap();
    append(&mut second, "second");
    assert_eq!(listed(&store), [second.session_id().to_owned()]);

    remove_database();
    assert!(listed(&store).is_empty(), "no database, no sessions");
}

/// `log` behind the journal a host writes its task records through. The
/// journal's task writes take the store, not the log, so a test holds the
/// log locked while it makes them.
fn journaled(log: SessionLog) -> (Journal, std::sync::Arc<tokio::sync::Mutex<SessionLog>>) {
    let log = std::sync::Arc::new(tokio::sync::Mutex::new(log));
    (Journal::new(std::sync::Arc::clone(&log)), log)
}

/// Queue `text` for `agent` as a host does for a busy agent.
fn follow_up(log: &mut SessionLog, agent: AgentId, text: &str) {
    let content = [aj_models::types::UserContent::text(text)];
    let edit = aj_agent::queue::QueueEdit::FollowUp(&content);
    log.edit_input(agent, edit).expect("the input is saved");
}

/// What waits for `agent`, oldest first: what each item is, and its id.
fn waiting(log: &SessionLog, agent: AgentId) -> Vec<(&'static str, String)> {
    let label = |item: &aj_agent::queue::Waiting| match item {
        aj_agent::queue::Waiting::Input(..) => ("input", item.id().to_owned()),
        aj_agent::queue::Waiting::TaskNotification(_) => ("notification", item.id().to_owned()),
    };
    log.waiting(agent).iter().map(label).collect()
}

/// The texts of the inputs that wait for `agent`. Panics when anything
/// else waits for it.
fn input_texts(log: &SessionLog, agent: AgentId) -> Vec<String> {
    let text = |item: &aj_agent::queue::Waiting| match item {
        aj_agent::queue::Waiting::Input(_, input) => input.text(),
        other => panic!("unexpected {other:?}"),
    };
    log.waiting(agent).iter().map(text).collect()
}

/// The id of the input that waits for the main agent.
fn input_id(log: &SessionLog) -> String {
    let input = log.waiting(AgentId::Main).input();
    input.expect("an input waits").1.id
}

/// An input is saved before the edit returns, or the edit fails and
/// nothing waits. A later process finds what was saved by opening the
/// session.
#[test]
fn a_pending_input_is_saved_or_the_save_fails() {
    use aj_agent::events::AgentId::{Main, Sub};
    use aj_agent::queue::QueueEdit;

    let root = tempfile::tempdir().unwrap();
    let store = project(root.path(), "p");
    let mut log = SessionLog::create(&store).unwrap();
    let id = log.session_id().to_owned();
    let text = [aj_models::types::UserContent::text("for a sub-agent")];

    // A sub-agent without a run has no thread to save a message under.
    // The save says so and nothing waits.
    let refused = log.edit_input(Sub(7), QueueEdit::FollowUp(&text));
    let refused = refused.unwrap_err().to_string();
    assert!(refused.contains("has no thread"), "{refused}");
    assert!(log.waiting(Sub(7)).is_empty());
    assert!(log.edit_input(Main, QueueEdit::Withdraw).unwrap().is_none());

    append(&mut log, "first");
    // A save the store refuses leaves nothing waiting.
    store.refuse_sqlite_pending_writes();
    let content = [aj_models::types::UserContent::text("refused")];
    assert!(log.edit_input(Main, QueueEdit::FollowUp(&content)).is_err());
    assert!(log.waiting(Main).is_empty(), "acknowledged without a save");
    store.allow_sqlite_pending_writes();

    follow_up(&mut log, Main, "withdrawn");
    let withdrawn = log.edit_input(Main, QueueEdit::Withdraw).unwrap();
    assert_eq!(withdrawn.as_deref(), Some("withdrawn"));
    follow_up(&mut log, Main, "kept");
    // An edit keeps the one input and its id, and a refused one keeps
    // what was saved.
    let saved = input_id(&log);
    follow_up(&mut log, Main, "and more");
    store.refuse_sqlite_pending_writes();
    assert!(log.edit_input(Main, QueueEdit::Steer("refused")).is_err());
    assert!(log.edit_input(Main, QueueEdit::Withdraw).is_err());
    store.allow_sqlite_pending_writes();
    assert_eq!(input_texts(&log, Main), ["kept\nand more"]);
    assert_eq!(input_id(&log), saved);
    assert!(log.edit_input(Sub(7), QueueEdit::FollowUp(&text)).is_err());
    drop(log);

    let log = SessionLog::resume(&store, &id).unwrap();
    assert_eq!(input_texts(&log, Main), ["kept\nand more"]);
    assert_eq!(input_id(&log), saved);
}

/// The append that delivers pending work removes its saved copy in the same
/// transaction: when the copy cannot be removed, the message is not stored.
#[test]
fn a_delivery_that_cannot_retire_its_pending_row_stores_nothing() {
    use aj_agent::events::AgentId::Main;
    use aj_agent::queue::{PendingKind, WaitingKind};

    let root = tempfile::tempdir().unwrap();
    let store = project(root.path(), "p");
    let mut log = SessionLog::create(&store).unwrap();
    append(&mut log, "first");
    let id = log.session_id().to_owned();
    follow_up(&mut log, Main, "queued");
    let saved = input_id(&log);
    let follow_ups = WaitingKind::Input(PendingKind::FollowUp);

    store.refuse_sqlite_pending_writes();
    let delivered = LogEntryKind::Message {
        message: log.next_waiting(Main, follow_ups).expect("it waits"),
    };
    assert!(log.append(AgentId::Main, delivered.clone()).is_err());
    assert_eq!(input_id(&log), saved, "it still waits in this process");
    drop(log);

    let mut log = SessionLog::resume(&store, &id).unwrap();
    assert_eq!(log.last_seq(), 1, "the message was stored without retiring");
    assert_eq!(input_id(&log), saved);
    // The refused append left the session's version alone, so the next
    // one is not taken for a stale writer's.
    store.allow_sqlite_pending_writes();
    log.append(AgentId::Main, delivered).unwrap();
    assert_eq!(log.last_seq(), 2);
    assert!(log.waiting(Main).is_empty());
    drop(log);
    let log = SessionLog::resume(&store, &id).unwrap();
    assert_eq!(log.last_seq(), 2, "the message is stored once");
    assert!(log.waiting(Main).is_empty(), "and its row is gone");
}

/// A session comes to exist with its label and archive marker, in the
/// transaction of its first entry.
#[test]
fn a_session_is_created_with_what_waited_for_it_or_not_at_all() {
    let root = tempfile::tempdir().unwrap();
    let store = project(root.path(), "p");
    // The database exists before the fault below is installed in it.
    append(&mut SessionLog::create(&store).unwrap(), "another");

    // The label and the archive marker are part of the row the session is
    // created as, not a write that follows it.
    let mut log = SessionLog::create(&store).unwrap();
    let id = log.session_id().to_owned();
    log.set_tag(Some("label")).unwrap();
    log.set_archived(true).unwrap();
    store.refuse_sqlite_annotation_writes();
    append(&mut log, "first");
    drop(log);
    assert_eq!(store.read_tag(&id).unwrap().as_deref(), Some("label"));
    assert!(store.read_archived(&id).unwrap());
    store.allow_sqlite_annotation_writes();
}

/// What the store keeps of a session's threads, in the order they
/// started: each one's kind, the thread it continues from by its
/// place in this list with the position it continues at, and the IDs of
/// its entries.
type Threads = Vec<(String, Option<(usize, u64)>, Vec<String>)>;

fn threads(store: &ProjectSessions, id: &str) -> Threads {
    let raw = rusqlite::Connection::open(store.sqlite_path()).unwrap();
    let mut rows = raw
        .prepare(
            "SELECT t.id, t.kind, t.parent, t.forked_at FROM threads t
             JOIN sessions s ON s.id = t.session
             WHERE s.project = ?1 AND s.name = ?2 ORDER BY t.id",
        )
        .unwrap();
    let rows: Vec<(i64, String, Option<i64>, Option<i64>)> = rows
        .query_map([store.project_id(), id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let place = |thread: i64| rows.iter().position(|row| row.0 == thread).unwrap();
    let mut records = raw
        .prepare("SELECT entry_id FROM entries WHERE thread = ?1 ORDER BY seq")
        .unwrap();
    rows.iter()
        .map(|(thread, kind, parent, forked_at)| {
            let ids = records.query_map([thread], |row| row.get(0)).unwrap();
            (
                kind.clone(),
                parent.map(|parent| (place(parent), u64::try_from(forked_at.unwrap()).unwrap())),
                ids.collect::<Result<_, _>>().unwrap(),
            )
        })
        .collect()
}

/// Move the head to `head`.
fn switch(log: &mut SessionLog, head: &String) {
    log.set_head(head.clone()).unwrap();
}

/// A session with a system prompt and the entry of what it was assembled
/// from, as a host creates one. Returns the IDs of the two entries.
fn a_prompted_session(store: &ProjectSessions) -> (SessionLog, String, String) {
    let mut log = SessionLog::create(store).unwrap();
    let prompt = log.set_system_prompt("be brief".into()).unwrap().id;
    let context = aj_session::SessionContext {
        system_prompt: None,
        files: Vec::new(),
        skills: Vec::new(),
    };
    let context = log
        .append(AgentId::Main, LogEntryKind::Context { context })
        .unwrap()
        .id;
    (log, prompt, context)
}

/// A session is one thread from the system prompt on. Starting over
/// at the prompt starts a second one that continues from the prompt, and
/// each branch reads back with its own model context.
#[test]
fn a_session_begins_in_one_thread_and_starting_over_branches_from_the_prompt() {
    let root = tempfile::tempdir().unwrap();
    let store = project(root.path(), "p");
    let (mut log, prompt, context_record) = a_prompted_session(&store);
    let id = log.session_id().to_owned();
    assert!(store.list_sessions().unwrap().is_empty(), "not stored yet");
    let ids = |log: &SessionLog| -> Vec<String> {
        let entries = log.all();
        let entries = entries.entries_in_order();
        entries.iter().map(|entry| entry.id.clone()).collect()
    };
    tool_turn(&mut log, 0);
    let first = ids(&log);
    assert_eq!(first[..2], [prompt.clone(), context_record.clone()]);
    assert_eq!(first.len(), 5);
    let one = |ids: &[String]| vec![("main".to_owned(), None, ids.to_vec())];
    assert_eq!(threads(&store, &id), one(&first));

    // A reopened session goes on in the same thread.
    drop(log);
    let mut log = SessionLog::resume(&store, &id).unwrap();
    tool_turn(&mut log, 1);
    let tip = log.head().unwrap().clone();
    let mut first = ids(&log);
    assert_eq!(first.len(), 8);
    assert_eq!(threads(&store, &id), one(&first));
    let whole: Vec<String> = [turn_lines(0), turn_lines(1)].concat();
    assert_eq!(context(&log, &tip), whole);

    // The prompt can be a head. The entry beside it cannot.
    assert!(matches!(
        log.set_head(context_record),
        Err(SessionError::InvalidHead(_))
    ));
    log.set_head(prompt.clone()).unwrap();
    assert!(context(&log, &prompt).is_empty());
    tool_turn(&mut log, 2);
    let second: Vec<String> = ids(&log)[first.len()..].to_vec();
    let branch = log.head().unwrap().clone();
    let mut expected = one(&first);
    expected.push(("main".to_owned(), Some((0, 1)), second.clone()));
    assert_eq!(threads(&store, &id), expected);
    // A second start over is another branch from the prompt.
    log.set_head(prompt.clone()).unwrap();
    let third = append(&mut log, "third start");
    expected.push(("main".to_owned(), Some((0, 1)), vec![third.clone()]));
    assert_eq!(threads(&store, &id), expected);
    log.set_head(branch.clone()).unwrap();
    drop(log);

    // A reopen is on the thread last appended to: the switch stored
    // nothing. Each branch has the model context it had, and a client of
    // the branch from the prompt is given the session's context entry.
    let mut log = SessionLog::resume(&store, &id).unwrap();
    assert_eq!(log.head(), Some(&third));
    switch(&mut log, &branch);
    let (_, tail) = tail_block(&log);
    let contexts = tail
        .entries
        .iter()
        .filter(|placed| matches!(placed.entry.entry, LogEntryKind::Context { .. }));
    assert_eq!(contexts.count(), 1);
    for (head, lines) in [
        (&branch, turn_lines(2).to_vec()),
        (&tip, whole),
        (&third, vec!["user: third start".to_owned()]),
        (&prompt, Vec::new()),
    ] {
        switch(&mut log, head);
        assert_eq!(context(&log, head), lines, "the branch ending at {head}");
    }
    // The switch to the prompt started no branch: no entry is there yet.
    assert_eq!(threads(&store, &id), expected);
    // The next message on the first thread still continues it.
    switch(&mut log, &tip);
    first.push(append(&mut log, "on"));
    expected[0].2 = first;
    assert_eq!(threads(&store, &id), expected);
}

/// How many writes the session database has committed (see
/// [`ProjectSessions::committed_writes`]) and how many
/// threads the session has.
fn selection(store: &ProjectSessions, id: &str) -> (u64, i64) {
    let raw = rusqlite::Connection::open(store.sqlite_path()).unwrap();
    let sql = "SELECT COUNT(*) FROM threads t JOIN sessions s ON s.id = t.session
               WHERE s.project = ?1 AND s.name = ?2";
    let count = raw
        .query_row(sql, [store.project_id(), id], |row| row.get(0))
        .unwrap();
    (store.committed_writes(), count)
}

/// A branch is a draft until its first work. A switch to an earlier entry
/// stores nothing, and neither does a settings entry appended there. A
/// process that ends there reopens on the thread last appended to.
/// The first message creates the branch with the entries that waited. A
/// switch to a thread's last entry stores nothing either, so a
/// reopen follows what was appended and not what was looked at.
#[test]
fn a_fork_is_a_draft_until_its_first_message_and_no_switch_is_stored() {
    let root = tempfile::tempdir().unwrap();
    let store = project(root.path(), "p");
    let mut log = SessionLog::create(&store).unwrap();
    let first = append(&mut log, "first");
    let tip = append(&mut log, "second");
    let id = log.session_id().to_owned();
    // A connection that stays open, so closing the log does not restart
    // the write-ahead log the writes are counted in.
    let open = rusqlite::Connection::open(store.sqlite_path()).unwrap();
    let sessions = "SELECT COUNT(*) FROM sessions";
    assert_eq!(open.query_row(sessions, [], |row| row.get(0)), Ok(1));

    let before = selection(&store, &id);
    assert_eq!(before.1, 1);
    log.set_head(first.clone()).unwrap();
    assert_eq!(log.head(), Some(&first));
    assert!(log.is_draft());
    let waiting = log
        .append(
            AgentId::Main,
            LogEntryKind::ModelChange {
                provider: "provider".into(),
                model_id: "abandoned".into(),
                context_window: 1000,
            },
        )
        .unwrap();
    assert_eq!(log.head(), Some(&waiting.id), "reads see the draft");
    assert_eq!(selection(&store, &id), before, "the draft wrote");
    drop(log);
    let mut log = SessionLog::resume(&store, &id).unwrap();
    assert_eq!(log.head(), Some(&tip), "the draft outlived its process");
    assert!(log.find(&waiting.id).unwrap().is_none());

    // A draft that is left for another entry is forgotten.
    log.set_head(first.clone()).unwrap();
    let left = log
        .append(
            AgentId::Main,
            LogEntryKind::ModelChange {
                provider: "provider".into(),
                model_id: "left".into(),
                context_window: 1000,
            },
        )
        .unwrap();
    switch(&mut log, &tip);
    assert!(!log.is_draft() && log.find(&left.id).unwrap().is_none());
    assert_eq!(log.last_seq(), 2);

    // The first message creates the branch, with the settings entry that
    // waited for it, in one write.
    log.set_head(first.clone()).unwrap();
    let setting = log
        .append(
            AgentId::Main,
            LogEntryKind::ModelChange {
                provider: "provider".into(),
                model_id: "model".into(),
                context_window: 1000,
            },
        )
        .unwrap();
    // An entry of a draft has no position.
    assert_eq!((setting.seq, log.last_seq()), (0, 2));
    assert_eq!(selection(&store, &id), before);
    let on = append(&mut log, "on the branch");
    assert!(!log.is_draft());
    assert_eq!(selection(&store, &id), (before.0 + 1, 2));
    let filed = threads(&store, &id);
    let records = vec![setting.id.clone(), on.clone()];
    assert_eq!(filed[1], ("main".to_owned(), Some((0, 1)), records));
    assert_eq!(log.last_seq(), 4);

    // The end of a thread is switched to without a write, so a
    // reopen is on the branch, which was appended to last.
    let written = selection(&store, &id);
    switch(&mut log, &tip);
    assert_eq!(selection(&store, &id), written, "the switch wrote");
    drop(log);
    let mut log = SessionLog::resume(&store, &id).unwrap();
    assert_eq!(log.head(), Some(&on));
    // Something done after a switch makes it last.
    switch(&mut log, &tip);
    let later = append(&mut log, "third");
    drop(log);
    let log = SessionLog::resume(&store, &id).unwrap();
    assert_eq!(log.head(), Some(&later));
    assert_eq!(selection(&store, &id).1, 2);
}

/// A creation the store refuses writes nothing and leaves the draft as it
/// was, for a session and for a branch. The same action then creates it
/// with every entry that waited.
#[test]
fn a_refused_creation_leaves_the_draft_as_it_was() {
    let root = tempfile::tempdir().unwrap();
    let store = project(root.path(), "p");
    let shown = |log: &SessionLog| -> Vec<String> {
        let all = log.all();
        let entries = all.entries_in_order().into_iter();
        entries.map(|entry| entry.id.clone()).collect()
    };
    // Each first action a draft can get, refused: an input and work.
    let refused = |log: &mut SessionLog| {
        let before = (shown(log), log.head().cloned(), log.last_seq());
        store.refuse_sqlite_entry_writes(true);
        let content = [aj_models::types::UserContent::text("refused")];
        let edit = aj_agent::queue::QueueEdit::FollowUp(&content);
        assert!(log.edit_input(AgentId::Main, edit).is_err());
        assert!(log.append(AgentId::Main, message("refused")).is_err());
        store.refuse_sqlite_entry_writes(false);
        assert!(log.is_draft() && log.write_failure().is_none());
        assert_eq!((shown(log), log.head().cloned(), log.last_seq()), before);
        assert!(log.waiting(AgentId::Main).is_empty());
    };

    // A session.
    let (mut log, prompt, context) = a_prompted_session(&store);
    let id = log.session_id().to_owned();
    let model = log
        .append(
            AgentId::Main,
            LogEntryKind::ModelChange {
                provider: "provider".into(),
                model_id: "model".into(),
                context_window: 1000,
            },
        )
        .unwrap()
        .id;
    refused(&mut log);
    assert!(!log.is_durable() && store.list_sessions().unwrap().is_empty());
    let first = append(&mut log, "first");
    let created = vec![prompt, context, model, first.clone()];
    assert_eq!(threads(&store, &id), [("main".to_owned(), None, created)]);
    append(&mut log, "second");

    // A branch.
    log.set_head(first).unwrap();
    let setting = log
        .append(
            AgentId::Main,
            LogEntryKind::ModelChange {
                provider: "provider".into(),
                model_id: "other".into(),
                context_window: 1000,
            },
        )
        .unwrap()
        .id;
    refused(&mut log);
    assert_eq!(threads(&store, &id).len(), 1, "a refused branch was stored");
    assert_eq!(log.head(), Some(&setting));
    follow_up(&mut log, AgentId::Main, "accepted");
    assert!(!log.is_draft());
    let branch = ("main".to_owned(), Some((0, 4)), vec![setting]);
    assert_eq!(threads(&store, &id)[1], branch);
    drop(log);
    let log = SessionLog::resume(&store, &id).unwrap();
    assert_eq!(input_texts(&log, AgentId::Main), ["accepted"]);
}

/// The first input accepted on a draft creates what it is for and is
/// saved with it, in one write: a session with the entries that waited,
/// or a branch. A process that ends before the input's message is appended
/// reopens on that thread with the input pending. A thread
/// left without an entry and without input is never landed on.
#[test]
fn the_first_input_creates_its_session_or_fork_and_is_saved_with_it() {
    let root = tempfile::tempdir().unwrap();
    let store = project(root.path(), "p");
    let restored = |log: &SessionLog| input_texts(log, AgentId::Main);

    // A session: its prompt, context and label are stored with the input.
    let (mut log, prompt, context_record) = a_prompted_session(&store);
    let id = log.session_id().to_owned();
    log.set_tag(Some("kept")).unwrap();
    assert!(log.is_draft() && !log.is_durable());
    assert!(store.list_sessions().unwrap().is_empty());
    follow_up(&mut log, AgentId::Main, "hello");
    assert!(!log.is_draft() && log.is_durable());
    assert_eq!(store.committed_writes(), 1, "one transaction");
    let created = vec![prompt.clone(), context_record];
    assert_eq!(threads(&store, &id), [("main".to_owned(), None, created)]);
    assert_eq!(restored(&log), ["hello"]);
    drop(log);
    let mut log = SessionLog::resume(&store, &id).unwrap();
    assert_eq!(restored(&log), ["hello"]);
    assert_eq!(store.read_tag(&id).unwrap().as_deref(), Some("kept"));
    // The message the input becomes continues the thread and takes
    // the saved copy with it.
    let saved = input_id(&log);
    let hello = add_as(&mut log, &saved, "hello");
    assert!(restored(&log).is_empty());
    assert_eq!(threads(&store, &id)[0].2.last(), Some(&hello));
    let tip = append(&mut log, "second");

    // A branch: the thread row, and the input.
    log.set_head(hello.clone()).unwrap();
    let before = selection(&store, &id);
    follow_up(&mut log, AgentId::Main, "at the fork");
    assert_eq!(selection(&store, &id), (before.0 + 1, 2));
    assert_eq!(
        threads(&store, &id)[1],
        ("main".to_owned(), Some((0, 3)), Vec::new())
    );
    assert_eq!(log.head(), Some(&hello));
    drop(log);
    // The reopen lands on the branch, which holds no entry of its own, and
    // the next message is its first.
    let mut log = SessionLog::resume(&store, &id).unwrap();
    assert_eq!(log.head(), Some(&hello));
    assert_eq!(restored(&log), ["at the fork"]);
    assert_eq!(log.latest_leaf(AgentId::Main), Some(tip.clone()));
    let saved = input_id(&log);
    let forked = add_as(&mut log, &saved, "at the fork");
    assert!(restored(&log).is_empty());
    assert_eq!(threads(&store, &id)[1].2, std::slice::from_ref(&forked));
    assert_eq!(selection(&store, &id).1, 2, "the fork was continued");

    // A branch whose input is withdrawn before any message holds nothing. A
    // reopen is not on it, and no branch shows.
    log.set_head(hello.clone()).unwrap();
    follow_up(&mut log, AgentId::Main, "withdrawn");
    let withdraw = aj_agent::queue::QueueEdit::Withdraw;
    log.edit_input(AgentId::Main, withdraw).unwrap();
    assert_eq!(selection(&store, &id).1, 3);
    drop(log);
    let mut log = SessionLog::resume(&store, &id).unwrap();
    assert_eq!(log.head(), Some(&forked));
    assert!(restored(&log).is_empty());
    // Every reader of the whole session passes over it.
    assert_eq!(log.len(), 5);
    let exported = store.export_jsonl(&id, &root.path().join("out")).unwrap();
    let copy = project(root.path(), "copy");
    assert_eq!(copy.import_jsonl(&exported).unwrap(), id);
    assert_eq!(threads(&copy, &id), threads(&store, &id));
    // Another branch at the same entry is its own thread.
    switch(&mut log, &hello);
    let again = append(&mut log, "again");
    let filed = threads(&store, &id);
    assert_eq!(filed.len(), 4);
    assert_eq!(filed[2].2, Vec::<String>::new());
    assert_eq!(filed[3], ("main".to_owned(), Some((0, 3)), vec![again]));
}

/// At an earlier entry the main agent has no thread until the branch
/// is created. No task or notification is saved for it there: the save
/// is an error and is not filed under the thread the session was on.
/// From the branch's creation on, work belongs to the branch.
#[test]
fn work_accepted_at_an_earlier_entry_belongs_to_the_branch_that_starts_there() {
    use aj_agent::events::AgentId::Main;
    use aj_agent::message::{TaskNotification, TaskNotificationKind, TaskOutcome};
    use aj_session::TaskRecord;

    let root = tempfile::tempdir().unwrap();
    let store = project(root.path(), "p");
    let (log, prompt, _) = a_prompted_session(&store);
    let (_original, shared_log) = journaled(log);
    let mut log = shared_log.try_lock().unwrap();
    let tip = append(&mut log, "first");
    let id = log.session_id().to_owned();
    let restored = |log: &SessionLog| input_texts(log, Main);
    let recorded = |log: &SessionLog| log.restore_tasks(AgentId::Main).unwrap();
    let task = TaskRecord {
        id: 1,
        owner: Main,
        call_id: "call".into(),
        command: "make".into(),
        pid: 4242,
        process_start: 99,
        output_path: "/tmp/out.log".into(),
        exit_path: "/tmp/out.exit".into(),
        started_at: chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
    };
    let notice = AgentMessage::task_notification(TaskNotification::new(
        "agent run".into(),
        TaskNotificationKind::Bash,
        TaskOutcome::Succeeded,
        "done".into(),
    ));

    log.set_head(prompt.clone()).unwrap();
    drop(log);
    let draft_journal = aj_session::Journal::new(std::sync::Arc::clone(&shared_log));
    let mut log = shared_log.try_lock().unwrap();
    let before = selection(&store, &id);
    let refusals = [
        ("task start", draft_journal.start_task(&task).err()),
        ("task end", log.finish_task(9, Main, &notice).err()),
        ("notice", log.save_task_notification(Main, &notice).err()),
    ];
    for (write, refusal) in refusals {
        let refusal = refusal.unwrap_or_else(|| panic!("{write} was saved"));
        let refusal = refusal.to_string();
        assert!(refusal.contains("has no thread"), "{write}: {refusal}");
    }
    assert_eq!(selection(&store, &id), before);
    assert!(restored(&log).is_empty() && recorded(&log).is_empty());
    // Nothing was filed under the thread the session was on.
    switch(&mut log, &tip);
    assert!(restored(&log).is_empty() && recorded(&log).is_empty());

    // The first message at the entry starts the branch, and work accepted
    // from then on is the branch's.
    switch(&mut log, &prompt);
    drop(log);
    let journal = aj_session::Journal::new(std::sync::Arc::clone(&shared_log));
    let mut log = shared_log.try_lock().unwrap();
    let started = append(&mut log, "start over");
    follow_up(&mut log, Main, "on the branch");
    assert!(
        draft_journal.start_task(&task).is_err(),
        "an abandoned draft never acquires another draft's thread"
    );
    journal.start_task(&task).unwrap();
    assert_eq!(restored(&log), ["on the branch"]);
    assert_eq!(recorded(&log), std::slice::from_ref(&task));
    switch(&mut log, &tip);
    assert!(restored(&log).is_empty() && recorded(&log).is_empty());
    // The prompt is where another branch would start.
    switch(&mut log, &prompt);
    assert!(restored(&log).is_empty() && recorded(&log).is_empty());
    switch(&mut log, &started);
    drop(log);
    drop(journal);
    let log = SessionLog::resume(&store, &id).unwrap();
    assert_eq!(log.head(), Some(&started));
    assert_eq!(restored(&log), ["on the branch"]);
    assert_eq!(recorded(&log), [task]);
}

/// A recorded task ends on the thread it was recorded on, wherever its
/// owner is by then. The main agent on a draft has no thread, and the end
/// of a task it started earlier is still saved: the record is removed and
/// the notification is stored on the task's thread.
#[test]
fn a_recorded_task_ends_on_its_thread_while_its_owner_is_on_a_draft() {
    use aj_agent::events::AgentId::Main;
    use aj_agent::message::{TaskNotification, TaskNotificationKind, TaskOutcome};
    use aj_session::TaskRecord;

    let root = tempfile::tempdir().unwrap();
    let store = project(root.path(), "p");
    let (log, prompt, _) = a_prompted_session(&store);
    let (journal, log) = journaled(log);
    let mut log = log.try_lock().unwrap();
    let tip = append(&mut log, "first");
    let id = log.session_id().to_owned();
    let task = TaskRecord {
        id: 1,
        owner: Main,
        call_id: "call".into(),
        command: "make".into(),
        pid: 4242,
        process_start: 99,
        output_path: "/tmp/out.log".into(),
        exit_path: "/tmp/out.exit".into(),
        started_at: chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
    };
    let notice = AgentMessage::task_notification(TaskNotification::new(
        "make".into(),
        TaskNotificationKind::Bash,
        TaskOutcome::Succeeded,
        "exit 0".into(),
    ));
    journal.start_task(&task).unwrap();
    assert_eq!(store.task_records().unwrap().len(), 1);

    // "Branch before this message": a draft, so the agent has no thread.
    switch(&mut log, &prompt);
    assert!(log.is_draft());
    journal.finish_task(1, Main, &notice).unwrap();
    assert!(store.task_records().unwrap().is_empty());
    assert!(waiting(&log, Main).is_empty(), "nothing waits on the draft");

    // The notification waits where the task ran, in this host and the next.
    let waits = [("notification", notice.id().to_owned())];
    switch(&mut log, &tip);
    assert_eq!(waiting(&log, Main), waits);
    drop(log);
    drop(journal);
    let log = SessionLog::resume(&store, &id).unwrap();
    assert_eq!(log.head(), Some(&tip));
    assert_eq!(waiting(&log, Main), waits);
}

/// An export is the entries in append order as they were written, also
/// for a session with a branch from the system prompt, and importing it
/// files them under the same threads.
#[test]
fn a_session_with_a_branch_from_the_prompt_exports_what_was_appended() {
    let root = tempfile::tempdir().unwrap();
    let (live, copy) = (project(root.path(), "live"), project(root.path(), "copy"));
    let (mut log, prompt, _) = a_prompted_session(&live);
    tool_turn(&mut log, 0);
    log.set_head(prompt).unwrap();
    tool_turn(&mut log, 1);
    let id = log.session_id().to_owned();
    // The log has held every entry since it wrote the first.
    let snapshot = log.all();
    assert_eq!(u64::try_from(snapshot.len()).ok(), Some(log.last_seq()));
    let mut appended = String::new();
    for entry in snapshot.entries_in_order() {
        appended.push_str(&serde_json::to_string(entry).unwrap());
        appended.push('\n');
    }
    assert_eq!(appended.lines().count(), 8);
    drop(log);

    let file = live
        .export_jsonl(&id, &root.path().join("exported"))
        .unwrap();
    let exported: String = aj_session::read_jsonl(&file)
        .unwrap()
        .iter()
        .map(|entry| serde_json::to_string(entry).unwrap() + "\n")
        .collect();
    assert_eq!(exported, appended);
    assert_eq!(copy.import_jsonl(&file).unwrap(), id);
    let filed = threads(&live, &id);
    assert_eq!(filed.len(), 2);
    assert_eq!(filed[1].1, Some((0, 1)));
    assert_eq!(threads(&copy, &id), filed);
    let log = SessionLog::resume(&copy, &id).unwrap();
    let head = log.head().unwrap().clone();
    assert_eq!(context(&log, &head), turn_lines(1));
}

/// The turn state of each of the session's threads as stored, in the
/// order they started.
fn stored_turns(store: &ProjectSessions, id: &str) -> Vec<String> {
    let raw = rusqlite::Connection::open(store.sqlite_path()).unwrap();
    let sql = "SELECT t.turn FROM threads t JOIN sessions s ON s.id = t.session
               WHERE s.project = ?1 AND s.name = ?2 ORDER BY t.id";
    let mut rows = raw.prepare(sql).unwrap();
    let rows = rows.query_map([store.project_id(), id], |row| row.get(0));
    rows.unwrap().collect::<Result<_, _>>().unwrap()
}

/// A thread stores whether its turn is working, and the entries of the
/// turn are what change it: input a model has to answer stores it as
/// working, the assistant message that ends the turn stores it as idle,
/// each in the transaction that appends the entry. A log that comes to be
/// on a thread whose turn it does not run reads a working turn as
/// interrupted while the branch is unanswered. Interrupted is never stored.
#[test]
fn a_turn_is_stored_on_its_thread_by_the_entries_of_the_turn() {
    use aj_session::TurnState::{Idle, Interrupted, Working};

    let root = tempfile::tempdir().unwrap();
    let store = project(root.path(), "p");
    let reopened = |id: &str| SessionLog::resume(&store, id).unwrap();
    let answer = || Message::Assistant(AssistantMessage::empty());

    // On a draft the main agent has no thread to hold a turn, and a turn
    // that starts there stores nothing until its first entry.
    let mut log = SessionLog::create(&store).unwrap();
    let id = log.session_id().to_owned();
    let unheld = log.set_turn(AgentId::Main, Working);
    let unheld = unheld.expect_err("no thread").to_string();
    assert!(unheld.contains("has no thread"), "{unheld}");
    log.start_turn(AgentId::Main);
    assert!(log.is_draft());

    // A prompt and its answer are two commits, and the turn state rides
    // on them.
    let before = store.committed_writes();
    let first = append(&mut log, "first");
    assert_eq!(log.turn(AgentId::Main), Working);
    assert_eq!(stored_turns(&store, &id), ["working"]);
    let answered = add(&mut log, answer());
    assert_eq!(log.turn(AgentId::Main), Idle);
    assert_eq!(stored_turns(&store, &id), ["idle"]);
    assert_eq!(store.committed_writes(), before + 2);
    // Ending a turn that its entries ended already writes nothing.
    log.set_turn(AgentId::Main, Idle).unwrap();
    assert_eq!(store.committed_writes(), before + 2);

    // A process that ends mid-turn leaves it working, and the next reads
    // it as interrupted: after a prompt, a tool call and its result.
    for cut in [
        Message::User(UserMessage::text("second")),
        call("open"),
        result("open", "output"),
    ] {
        let tip = add(&mut log, cut);
        assert_eq!(stored_turns(&store, &id), ["working"]);
        drop(log);
        log = reopened(&id);
        assert_eq!(log.turn(AgentId::Main), Interrupted);
        assert_eq!(stored_turns(&store, &id), ["working"]);
        // It stays with its thread: an earlier entry ends none, and
        // coming back reads it again.
        log.set_head(answered.clone()).unwrap();
        assert_eq!(log.turn(AgentId::Main), Idle);
        switch(&mut log, &tip);
        assert_eq!(log.turn(AgentId::Main), Interrupted);
        // The turn that takes it up is no longer interrupted.
        log.start_turn(AgentId::Main);
        assert_eq!(log.turn(AgentId::Main), Working);
    }
    // An assistant message that failed or was aborted does not end the
    // turn: the attempt may be retried, and a process that ends meanwhile
    // leaves the turn to continue.
    let mut failed = AssistantMessage::empty();
    failed.stop_reason = aj_models::types::StopReason::Error;
    add(&mut log, Message::Assistant(failed));
    assert_eq!(stored_turns(&store, &id), ["working"]);

    // A turn that ends without a completed answer, by a failure or a
    // cancel while its tools ran for example, is stored idle by whoever
    // drives it.
    add(&mut log, call("cancelled"));
    let tip_cancelled = add(&mut log, result("cancelled", "cancelled"));
    assert_eq!(stored_turns(&store, &id), ["working"]);
    log.set_turn(AgentId::Main, Idle).unwrap();
    assert_eq!(stored_turns(&store, &id), ["idle"]);

    // An append that is not at the head starts a thread with a turn of
    // its own, and the other's stays.
    log.set_head(first.clone()).unwrap();
    let branch = append(&mut log, "branch");
    assert_eq!(log.turn(AgentId::Main), Working);
    assert_eq!(stored_turns(&store, &id), ["idle", "working"]);
    drop(log);
    let mut log = reopened(&id);
    assert_eq!(log.head(), Some(&branch));
    assert_eq!(log.turn(AgentId::Main), Interrupted);
    switch(&mut log, &tip_cancelled);
    assert_eq!(log.turn(AgentId::Main), Idle);
}

/// A sub-agent's final response ends its turn in the response's commit,
/// while its run still owes a report until its end record is stored.
#[tokio::test]
async fn a_sub_agents_turn_is_stored_on_its_own_thread() {
    use aj_agent::events::AgentId::Sub;
    use aj_agent::store::{SessionStore, TurnEnd};
    use aj_session::TurnState::{Idle, Interrupted, Working};

    let root = tempfile::tempdir().unwrap();
    let store = project(root.path(), "p");
    let settings = aj_agent::events::AgentSettings {
        context_window: 0,
        provider: "p".into(),
        model_id: "m".into(),
        thinking: "off".into(),
        thinking_display: String::new(),
        speed: "default".into(),
        verbosity: "default".into(),
    };
    let answer = || LogEntryKind::Message {
        message: AgentMessage::wire(Message::Assistant(AssistantMessage::empty())),
    };
    let (journal, log) = journaled(SessionLog::create(&store).unwrap());
    let mut log = log.try_lock().unwrap();
    let id = log.session_id().to_owned();
    let prompt = append(&mut log, "prompt");
    for agent in [1, 2] {
        log.append_subagent_spawn(
            agent,
            prompt.clone(),
            "task",
            "agent",
            None,
            true,
            &settings,
            false,
        )
        .unwrap();
    }
    assert_eq!(
        (log.turn(Sub(1)), journal.working_subs()),
        (Working, vec![1, 2])
    );
    assert_eq!(stored_turns(&store, &id), ["working", "working", "working"]);
    // The first child answers while the second is still in its turn.
    for agent in [1, 2] {
        log.append(AgentId::Sub(agent), message("task")).unwrap();
    }
    let before = store.committed_writes();
    log.append(AgentId::Sub(1), answer()).unwrap();
    assert_eq!(store.committed_writes(), before + 1);
    assert_eq!(journal.working_subs(), [2]);
    assert_eq!(stored_turns(&store, &id), ["working", "idle", "working"]);
    store.refuse_sqlite_turn_end_writes(true);
    // Installing and removing the fault trigger are writes of their own.
    let before_end = store.committed_writes();
    journal.turn_ended(Sub(1), TurnEnd::Finished).await.unwrap();
    assert_eq!(
        store.committed_writes(),
        before_end,
        "no separate turn-end commit"
    );
    store.refuse_sqlite_turn_end_writes(false);
    let completed = aj_agent::events::SubAgentConclusion::Completed;
    log.append_subagent_end(1, completed, "report", None)
        .unwrap();
    assert_eq!(journal.working_subs(), [2]);
    assert_eq!(stored_turns(&store, &id), ["working", "idle", "working"]);
    drop(log);
    drop(journal);

    // A later log is told which runs were left working, and reads one when
    // it picks the run up: interrupted while its task is unanswered.
    let (journal, log) = journaled(SessionLog::resume(&store, &id).unwrap());
    let mut log = log.try_lock().unwrap();
    let left = log.sub_agents_with_work().unwrap();
    assert_eq!(
        (left.len(), left[0].agent_id, left[0].working),
        (1, 2, true)
    );
    assert_eq!((log.turn(Sub(2)), journal.working_subs()), (Idle, vec![]));
    assert_eq!(log.pick_up_turn(2).unwrap(), Interrupted);
    assert_eq!(
        (log.turn(Sub(2)), journal.working_subs()),
        (Interrupted, vec![])
    );
    assert_eq!(stored_turns(&store, &id), ["working", "idle", "working"]);
    // A completed turn stays idle across reopen, and an idle agent has
    // nothing left for a later process, with or without a run-end record.
    log.append(AgentId::Sub(2), answer()).unwrap();
    drop(log);
    drop(journal);
    let mut log = SessionLog::resume(&store, &id).unwrap();
    assert_eq!(log.pick_up_turn(2).unwrap(), Idle);
    assert_eq!(stored_turns(&store, &id), ["working", "idle", "idle"]);
    assert!(log.sub_agents_with_work().unwrap().is_empty());
    log.append_subagent_end(2, completed, "report", None)
        .unwrap();
    log.set_turn(Sub(2), Working).unwrap();
    drop(log);

    // A log that has not read the run's turn does not know it, so ending
    // the turn is written and not taken for the idle it has in memory.
    let log = SessionLog::resume(&store, &id).unwrap();
    assert_eq!(stored_turns(&store, &id), ["working", "idle", "working"]);
    log.set_turn(Sub(2), Idle).unwrap();
    assert_eq!(stored_turns(&store, &id), ["working", "idle", "idle"]);
    drop(log);

    // An import starts no run and no turn.
    let copy = project(root.path(), "copy");
    let file = store.export_jsonl(&id, &root.path().join("exported"));
    assert_eq!(copy.import_jsonl(&file.unwrap()).unwrap(), id);
    assert_eq!(stored_turns(&copy, &id), ["idle", "idle", "idle"]);
}

/// What each of the session's sub-agent threads holds, in the order
/// they started: its stored turn, the texts of its pending inputs, the
/// call ids of its task records, and how many records it has.
fn sub_agent_rows(
    store: &ProjectSessions,
    id: &str,
) -> Vec<(String, Vec<String>, Vec<String>, usize)> {
    let raw = rusqlite::Connection::open(store.sqlite_path()).unwrap();
    let sql = "SELECT t.id, t.turn FROM threads t JOIN sessions s ON s.id = t.session
               WHERE s.project = ?1 AND s.name = ?2 AND t.kind = 'sub' ORDER BY t.id";
    let mut runs = raw.prepare(sql).unwrap();
    let runs = runs.query_map([store.project_id(), id], |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
    });
    let runs: Vec<_> = runs.unwrap().collect::<Result<_, _>>().unwrap();
    let texts = |sql: &str, run: i64| -> Vec<String> {
        let mut rows = raw.prepare(sql).unwrap();
        let rows = rows.query_map([run], |row| row.get(0)).unwrap();
        rows.collect::<Result<_, _>>().unwrap()
    };
    let rows = runs.into_iter().map(|(run, turn)| {
        let pending = "SELECT body FROM pending WHERE thread = ?1 ORDER BY rowid";
        let tasks = "SELECT call_id FROM tasks WHERE thread = ?1 ORDER BY rowid";
        let entries = "SELECT entry_id FROM entries WHERE thread = ?1";
        let count = texts(entries, run).len();
        (turn, texts(pending, run), texts(tasks, run), count)
    });
    rows.collect()
}

/// Imported history can reuse a child number on different branches. Every
/// write must use the run owned by the journal's immutable Main thread.
#[tokio::test]
async fn a_sub_agents_writes_go_to_its_bound_branch() {
    use aj_agent::events::{
        AgentId::{Main, Sub},
        SubAgentConclusion,
    };
    use aj_agent::store::SessionStore;
    use aj_session::{Journal, TaskRecord, TurnState};
    let root = tempfile::tempdir().unwrap();
    let store = project(root.path(), "p");
    let settings = aj_agent::events::AgentSettings {
        context_window: 0,
        provider: "p".into(),
        model_id: "m".into(),
        thinking: "off".into(),
        thinking_display: String::new(),
        speed: "default".into(),
        verbosity: "default".into(),
    };
    let mut initial = SessionLog::create(&store).unwrap();
    let id = initial.session_id().to_owned();
    let fork = append(&mut initial, "prompt");
    let first = append(&mut initial, "the first branch");
    let first_id = initial.current_branch_id().unwrap();
    initial
        .append_subagent_spawn(1, first, "task", "agent", None, true, &settings, false)
        .unwrap();
    initial.set_turn(Sub(1), TurnState::Idle).unwrap();
    switch(&mut initial, &fork);
    let second = append(&mut initial, "the second branch");
    let second_id = initial.current_branch_id().unwrap();
    initial
        .append_subagent_spawn(1, second, "task", "agent", None, true, &settings, false)
        .unwrap();
    initial.set_turn(Sub(1), TurnState::Idle).unwrap();
    let (journal, _) = journaled(initial);
    let first = journal.branch(first_id).await.unwrap();
    let second = journal.branch(second_id).await.unwrap();
    let nothing = ("idle".to_owned(), vec![], vec![], 1);
    assert_eq!(
        sub_agent_rows(&store, &id),
        [nothing.clone(), nothing.clone()]
    );

    async fn round(
        journal: &Journal,
        store: &ProjectSessions,
        session: &str,
        task_id: usize,
        name: &str,
    ) -> Vec<(String, Vec<String>, Vec<String>, usize)> {
        let content = [aj_models::types::UserContent::text(name)];
        journal
            .edit_input(Sub(1), aj_agent::queue::QueueEdit::FollowUp(&content))
            .await
            .unwrap();
        journal
            .start_task(&TaskRecord {
                id: task_id,
                owner: Sub(1),
                call_id: name.into(),
                command: "make".into(),
                pid: 4242,
                process_start: 99,
                output_path: "/tmp/out.log".into(),
                exit_path: "/tmp/out.exit".into(),
                started_at: chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
            })
            .unwrap();
        let result = AgentMessage::wire(Message::ToolResult(ToolResultMessage::text(
            name, "read", "output", false,
        )));
        journal.message(Sub(1), &result).await.unwrap();
        journal
            .record(|log| {
                log.append(
                    Sub(1),
                    LogEntryKind::ThinkingChange {
                        level: "low".into(),
                    },
                )?;
                assert!(
                    log.append_subagent_end(1, SubAgentConclusion::Completed, "done", None)?
                        .is_some()
                );
                Ok(())
            })
            .await
            .unwrap();
        journal.set_turn(Sub(1), TurnState::Working).unwrap();
        let rows = sub_agent_rows(store, session);
        journal
            .edit_input(Sub(1), aj_agent::queue::QueueEdit::Withdraw)
            .await
            .unwrap();
        let notice = AgentMessage::task_notification(aj_agent::message::TaskNotification::new(
            "make".into(),
            aj_agent::message::TaskNotificationKind::Bash,
            aj_agent::message::TaskOutcome::Succeeded,
            "exit 0".into(),
        ));
        journal.finish_task(task_id, Sub(1), &notice).unwrap();
        journal.message(Sub(1), &notice).await.unwrap();
        assert!(journal.waiting(Sub(1)).is_empty());
        journal.set_turn(Sub(1), TurnState::Idle).unwrap();
        rows
    }
    let wrote = |name: &str, records| {
        (
            "working".to_owned(),
            vec![name.to_owned()],
            vec![name.to_owned()],
            records,
        )
    };
    assert_eq!(
        round(&second, &store, &id, 1, "second").await,
        [nothing.clone(), wrote("second", 4)]
    );
    assert_eq!(
        round(&first, &store, &id, 2, "first").await,
        [wrote("first", 4), ("idle".to_owned(), vec![], vec![], 5)]
    );
    let first_view = first.record(|log| log.branch(Sub(1))).await.unwrap();
    let second_view = second.record(|log| log.branch(Sub(1))).await.unwrap();
    for view in [first_view, second_view] {
        assert_eq!(view.agent_branch(Sub(1)).unwrap().entries().len(), 5);
    }
    assert_eq!(
        sub_agent_rows(&store, &id)
            .iter()
            .map(|row| row.3)
            .sum::<usize>(),
        10
    );
    assert!(first.waiting(Main).is_empty());
    assert!(second.waiting(Main).is_empty());
}

/// Inherited history is not execution ownership. Both a run's report and a
/// recorded command's notification retain their original destination.
#[test]
fn a_fork_does_not_inherit_work_or_redirect_its_reports() {
    use aj_agent::events::{
        AgentId::{Main, Sub},
        AgentSettings, SubAgentConclusion,
    };
    use aj_agent::message::{TaskNotification, TaskNotificationKind, TaskOutcome};
    use aj_session::TaskRecord;
    for materialized in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let store = project(root.path(), "p");
        let (journal, log) = journaled(SessionLog::create(&store).unwrap());
        let mut log = log.try_lock().unwrap();
        let fork_at = append(&mut log, "delegate here");
        let original_branch = log.current_branch_id().unwrap();
        let settings = AgentSettings {
            context_window: 0,
            provider: "p".into(),
            model_id: "m".into(),
            thinking: "off".into(),
            thinking_display: String::new(),
            speed: "default".into(),
            verbosity: "default".into(),
        };
        log.append_subagent_spawn(
            1,
            fork_at.clone(),
            "task",
            "agent",
            None,
            true,
            &settings,
            false,
        )
        .unwrap();
        journal
            .start_task(&TaskRecord {
                id: 1,
                owner: Sub(1),
                call_id: "bash".into(),
                command: "make".into(),
                pid: 4242,
                process_start: 99,
                output_path: "/tmp/out.log".into(),
                exit_path: "/tmp/out.exit".into(),
                started_at: chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
            })
            .unwrap();
        let original_tip = append(&mut log, "original later message");
        assert!(log.owns_sub_agent(1));
        log.set_head(fork_at).unwrap();
        assert!(log.is_draft());
        assert!(!log.owns_sub_agent(1));
        assert!(log.sub_agents_with_work().unwrap().is_empty());
        assert!(log.restore_tasks(Sub(1)).unwrap().is_empty());
        assert!(
            log.branch(Sub(1)).unwrap().agent_branch(Sub(1)).is_some(),
            "history remains readable"
        );
        let fork_tip = materialized.then(|| append(&mut log, "independent fork"));
        let report = AgentMessage::task_notification(TaskNotification::new(
            "agent 1".into(),
            TaskNotificationKind::Agent,
            TaskOutcome::Succeeded,
            "original report".into(),
        ));
        log.bind_branch(original_branch)
            .unwrap()
            .append_subagent_end(
                1,
                SubAgentConclusion::Completed,
                "original report",
                Some(&report),
            )
            .unwrap();
        let command = AgentMessage::task_notification(TaskNotification::new(
            "make".into(),
            TaskNotificationKind::Bash,
            TaskOutcome::Succeeded,
            "command ended".into(),
        ));
        log.finish_task(1, Sub(1), &command).unwrap();
        assert_eq!(
            log.is_draft(),
            !materialized,
            "a report to the original branch does not materialize the fork"
        );
        assert!(log.waiting(Main).is_empty());
        assert!(log.waiting(Sub(1)).is_empty());
        let fork_tip = fork_tip.unwrap_or_else(|| append(&mut log, "independent fork"));
        assert!(!log.owns_sub_agent(1));
        assert!(log.waiting(Main).is_empty());
        log.set_head(original_tip).unwrap();
        assert!(log.owns_sub_agent(1));
        assert_eq!(log.waiting(Main).iter().count(), 1);
        assert_eq!(log.waiting(Main).iter().next().unwrap().id(), report.id());
        assert_eq!(log.waiting(Sub(1)).iter().count(), 1);
        assert!(log.restore_tasks(Sub(1)).unwrap().is_empty());
        log.set_head(fork_tip).unwrap();
        assert!(log.waiting(Main).is_empty());
        assert!(log.waiting(Sub(1)).is_empty());
    }
}

#[tokio::test]
async fn a_sub_agent_response_commits_its_end_and_notice_together() {
    use aj_agent::events::{
        AgentId::{Main, Sub},
        SubAgentConclusion,
    };
    use aj_agent::message::{TaskNotificationKind, TaskOutcome};
    use aj_agent::store::{SessionStore, SubAgentStart};
    use aj_session::{Committed, TurnState};

    // Exercise every failing write, as well as a report arriving while the
    // user views either a draft or a materialized fork of the parent.
    for case in ["response", "end", "notice", "success", "draft", "fork"] {
        let root = tempfile::tempdir().unwrap();
        let store = project(root.path(), "p");
        let mut initial = SessionLog::create(&store).unwrap();
        let fork_at = append(&mut initial, "delegate here");
        let (journal, log) = journaled(initial);
        let settings = aj_agent::events::AgentSettings {
            context_window: 0,
            provider: "p".into(),
            model_id: "m".into(),
            thinking: "off".into(),
            thinking_display: String::new(),
            speed: "default".into(),
            verbosity: "default".into(),
        };
        journal
            .sub_agent_start(&SubAgentStart {
                parent_context: None,
                child: 1,
                task: "task".into(),
                tool_name: "agent".into(),
                call_id: None,
                background: true,
                settings,
            })
            .await
            .unwrap();
        let original_tip = journal
            .record(|log| Ok(log.append(Main, sessions::message("original parent"))?.id))
            .await
            .unwrap();
        if matches!(case, "draft" | "fork") {
            // A legacy view can move without redirecting the bound writer.
            let mut log = log.lock().await;
            log.set_head(fork_at.clone()).unwrap();
            if case == "fork" {
                append(&mut log, "other branch");
            }
        }
        // Setup wrote through the raw log. Publish that setup before the
        // receiver measures the completion transaction below.
        journal.record(|_| Ok(())).await.unwrap();
        let mut response = AssistantMessage::empty();
        response
            .content
            .push(AssistantContent::Text(aj_models::types::TextContent {
                text: "done".into(),
                text_signature: None,
            }));
        let response = AgentMessage::wire(Message::Assistant(response));
        let notice = AgentMessage::task_notification(TaskNotification::new(
            "agent 1".into(),
            TaskNotificationKind::Agent,
            TaskOutcome::Succeeded,
            "done".into(),
        ));
        let raw = rusqlite::Connection::open(store.sqlite_path()).unwrap();
        let refusal = match case {
            "response" => Some(("entries", "NEW.type = 'assistant'")),
            "end" => Some(("entries", "NEW.type = 'sub_agent_end'")),
            "notice" => Some(("pending", "1")),
            _ => None,
        };
        if let Some((table, condition)) = refusal {
            raw.execute_batch(&format!(
                "CREATE TRIGGER refuse_completion BEFORE INSERT ON {table} WHEN {condition}
                 BEGIN SELECT RAISE(ABORT, 'completion refused'); END;"
            ))
            .unwrap();
        }
        let count = || {
            raw.query_row("SELECT count(*) FROM entries", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap()
        };
        let pending = || {
            raw.query_row("SELECT count(*) FROM pending", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap()
        };
        let before_count = count();
        let (id, before_tip, before_turn) = {
            let log = log.lock().await;
            (
                log.session_id().to_owned(),
                log.latest_leaf(Sub(1)),
                log.turn(Sub(1)),
            )
        };
        let before_writes = store.committed_writes();
        let before_turns = stored_turns(&store, &id);
        let mut stream = journal.stream();
        // A response that does not end its turn is no report.
        let mut aborted = AssistantMessage::empty();
        aborted.stop_reason = aj_models::types::StopReason::Aborted;
        let aborted = AgentMessage::wire(Message::Assistant(aborted));
        let unfinished = aj_agent::store::RunEnd::Reported(&aborted);
        let refused = journal.sub_agent_end(1, unfinished, None).await;
        let refused = refused.unwrap_err().to_string();
        assert!(refused.contains("ends its turn"), "{refused}");
        assert_eq!(store.committed_writes(), before_writes, "{case}");
        let reported = aj_agent::store::RunEnd::Reported(&response);
        let ended = journal.sub_agent_end(1, reported, Some(&notice)).await;
        if refusal.is_some() {
            assert!(ended.is_err(), "{case}");
            assert_eq!(store.committed_writes(), before_writes, "{case}");
            assert_eq!(count(), before_count, "{case}");
            assert_eq!(pending(), 0, "{case}");
            assert_eq!(stored_turns(&store, &id), before_turns, "{case}");
            let log = log.lock().await;
            assert_eq!(log.latest_leaf(Sub(1)), before_tip, "{case}");
            assert_eq!(log.turn(Sub(1)), before_turn, "{case}");
            assert!(journal.waiting(Main).is_empty());
            assert!(stream.try_recv().is_err(), "refused entries were published");
            continue;
        }
        ended.unwrap();
        assert_eq!(store.committed_writes(), before_writes + 1);
        assert_eq!(count(), before_count + 2);
        assert_eq!(pending(), 1);
        let Committed::Entries(batch, _) = stream.try_recv().unwrap() else {
            panic!("entries")
        };
        assert_eq!(batch.entries.len(), 2);
        let response_entry = &batch.entries[0];
        let end_entry = &batch.entries[1];
        assert_eq!(response_entry.entry.id, response.id());
        assert_eq!(end_entry.entry.parent_id.as_deref(), Some(response.id()));
        assert_eq!(end_entry.seq, response_entry.seq + 1);
        assert_eq!(end_entry.thread, response_entry.thread);
        assert!(
            matches!(&end_entry.entry.entry, LogEntryKind::SubAgentEnd { conclusion, report }
            if *conclusion == SubAgentConclusion::Completed && report == "done")
        );
        assert!(stream.try_recv().is_err());
        {
            let mut log = log.lock().await;
            assert_eq!(log.is_draft(), case == "draft");
            if matches!(case, "draft" | "fork") {
                assert!(log.waiting(Main).is_empty());
                assert_eq!(
                    journal.waiting(Main).notifications(),
                    1,
                    "the bound owner does not follow a legacy view"
                );
                log.set_head(original_tip).unwrap();
            }
            assert_eq!(journal.turn(Sub(1)), TurnState::Idle);
            assert_eq!(log.turn(Sub(1)), TurnState::Idle);
            assert_eq!(journal.waiting(Main).notifications(), 1);
            assert_eq!(
                waiting(&log, Main),
                [("notification", notice.id().to_owned())]
            );
        }
        // A run ends once. Neither a late kill nor a second report replaces
        // its end, and neither stores anything.
        use aj_agent::store::RunEnd;
        let mut later = AssistantMessage::empty();
        later
            .content
            .push(AssistantContent::Text(aj_models::types::TextContent {
                text: "later".into(),
                text_signature: None,
            }));
        let later = AgentMessage::wire(Message::Assistant(later));
        let before = store.committed_writes();
        for (child, end) in [
            (1, RunEnd::Failed("killed")),
            (1, RunEnd::Reported(&later)),
            (99, RunEnd::Reported(&later)),
        ] {
            let refused = journal.sub_agent_end(child, end, Some(&notice)).await;
            let refused = refused.unwrap_err().to_string();
            let why = if child == 1 {
                "already has its end record"
            } else {
                "has no run"
            };
            assert!(refused.contains(why), "{refused}");
        }
        assert_eq!(store.committed_writes(), before);
        assert_eq!(count(), before_count + 2);
        assert_eq!(pending(), 1);
        assert!(stream.try_recv().is_err());
        // What the child says in a later turn is a message like any other.
        journal.turn_started(Sub(1)).await.unwrap();
        journal.message(Sub(1), &later).await.unwrap();
        assert_eq!(count(), before_count + 3);
        assert_eq!(pending(), 1);
        assert_eq!(journal.turn(Sub(1)), TurnState::Idle);
    }
}

#[test]
fn interchange_preserves_tip_forks_empty_threads_and_annotations_without_work() {
    use aj_agent::message::{TaskNotificationKind, TaskOutcome};
    use aj_agent::queue::{PendingInput, PendingKind, Waiting};
    let root = tempfile::tempdir().unwrap();
    let source = project(root.path(), "source");
    let target = project(root.path(), "target");
    // Both projects share a database, so all source thread IDs already exist.
    let mut log = SessionLog::create(&source).unwrap();
    let tip = append(&mut log, "root");
    let branch = log
        .fork_branch(&tip, vec![message("tip fork")], None)
        .unwrap();
    let empty = log
        .fork_branch(
            &tip,
            Vec::new(),
            Some(Waiting::Input(
                PendingKind::FollowUp,
                PendingInput::new(vec![UserContent::text("omit this input")]),
            )),
        )
        .unwrap();
    log.start_run(1, tip.clone(), message("child")).unwrap();
    log.append(AgentId::Sub(1), message("child continues"))
        .unwrap();
    follow_up(&mut log, AgentId::Main, "omit root input");
    let notice = AgentMessage::task_notification(TaskNotification::new(
        "make".into(),
        TaskNotificationKind::Bash,
        TaskOutcome::Succeeded,
        "omit notice".into(),
    ));
    log.finish_task(1, AgentId::Main, &notice).unwrap();
    let id = log.session_id().to_owned();
    source.write_tag(&id, Some("session")).unwrap();
    source.write_archived(&id, true).unwrap();
    source.write_branch_tag(&id, branch, Some("tip")).unwrap();
    source.write_branch_tag(&id, empty, Some("empty")).unwrap();
    source.write_branch_archived(&id, empty, true).unwrap();
    assert_eq!(threads(&source, &id).len(), 4);
    assert!(threads(&source, &id)[2].2.is_empty());
    assert!(stored_turns(&source, &id).iter().any(|s| s != "idle"));
    // A recorded task is deliberately inert: exporting history must neither
    // inspect its process nor transfer a record for the importer to watch.
    let raw = rusqlite::Connection::open(source.sqlite_path()).unwrap();
    let inserted = raw
        .execute(
            "INSERT INTO tasks (session, id, thread, call_id, command, pid, process_start,
                            output_path, exit_path, started_at)
         SELECT s.id, 9, min(t.id), 'call', 'omit command', 999999, 1,
                'omit output', 'omit exit', '2026-01-01T00:00:00Z'
         FROM sessions s JOIN threads t ON t.session = s.id
         WHERE s.project = ?1 AND s.name = ?2 GROUP BY s.id",
            [source.project_id(), &id],
        )
        .unwrap();
    assert_eq!(inserted, 1);
    let file = source.export_jsonl(&id, &root.path().join("out")).unwrap();
    assert!(!file.parent().unwrap().join("meta").exists());
    let bytes = std::fs::read_to_string(&file).unwrap();
    assert!(!bytes.contains("omit"));
    assert_eq!(target.import_jsonl(&file).unwrap(), id);
    assert_eq!(threads(&source, &id), threads(&target, &id));
    assert_eq!(stored_turns(&target, &id), vec!["idle"; 4]);
    let before = source.branches(&id).unwrap();
    let after = target.branches(&id).unwrap();
    for (a, b) in before.iter().zip(&after) {
        assert_ne!(a.id, b.id);
        assert_eq!((&a.tag, a.archived, &a.head), (&b.tag, b.archived, &b.head));
    }
    let raw = rusqlite::Connection::open(target.sqlite_path()).unwrap();
    for table in ["pending", "tasks"] {
        let count: i64 = raw.query_row(&format!(
            "SELECT count(*) FROM {table} p JOIN sessions s ON s.id = p.session WHERE s.project = ?1 AND s.name = ?2"
        ), [target.project_id(), &id], |r| r.get(0)).unwrap();
        assert_eq!(count, 0);
    }
    assert_eq!(target.read_tag(&id).unwrap().as_deref(), Some("session"));
    assert!(target.read_archived(&id).unwrap());
    let again = target
        .export_jsonl(&id, &root.path().join("again"))
        .unwrap();
    assert_eq!(std::fs::read_to_string(again).unwrap(), bytes);
}

#[test]
fn interchange_keeps_a_pending_only_root_but_not_its_prompt() {
    let root = tempfile::tempdir().unwrap();
    let source = project(root.path(), "source");
    let target = project(root.path(), "target");
    let mut log = SessionLog::create(&source).unwrap();
    follow_up(&mut log, AgentId::Main, "not history yet");
    let id = log.session_id().to_owned();
    assert!(source.read_entries(&id).unwrap().is_empty());
    assert_eq!(threads(&source, &id).len(), 1);
    let root_id = source.branches(&id).unwrap()[0].id;
    source
        .write_branch_tag(&id, root_id, Some("empty root"))
        .unwrap();
    source.write_branch_archived(&id, root_id, true).unwrap();
    let file = source.export_jsonl(&id, &root.path().join("out")).unwrap();
    assert!(aj_session::read_jsonl(&file).unwrap().is_empty());
    target.import_jsonl(&file).unwrap();
    assert_eq!(threads(&target, &id), threads(&source, &id));
    let restored = SessionLog::resume(&target, &id).unwrap();
    assert!(waiting(&restored, AgentId::Main).is_empty());
    let lazy = project(root.path(), "lazy");
    std::fs::create_dir_all(lazy.sessions_dir()).unwrap();
    std::fs::copy(&file, lazy.sessions_dir().join(format!("{id}.jsonl"))).unwrap();
    drop(SessionLog::resume(&lazy, &id).unwrap());
    assert!(
        lazy.in_database(&id).unwrap(),
        "explicit empty structure is not an unsaved draft"
    );
    for store in [&target, &lazy] {
        let branches = store.branches(&id).unwrap();
        assert_eq!(branches.len(), 1);
        assert_eq!(branches[0].tag.as_deref(), Some("empty root"));
        assert!(branches[0].archived);
    }
}

#[test]
fn invalid_interchange_is_atomic_and_never_reconstructed_as_legacy() {
    let root = tempfile::tempdir().unwrap();
    let source = project(root.path(), "source");
    let target = project(root.path(), "target");
    let mut log = SessionLog::create(&source).unwrap();
    let tip = append(&mut log, "root");
    log.fork_branch(&tip, vec![message("fork")], None).unwrap();
    let id = log.session_id().to_owned();
    let file = source.export_jsonl(&id, &root.path().join("out")).unwrap();
    let original = std::fs::read_to_string(&file).unwrap();
    let records: Vec<serde_json::Value> = original
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    for case in [
        "version",
        "owner",
        "kind",
        "parent",
        "cycle",
        "tag",
        "thread_tag",
        "duplicate",
        "entry_parent",
        "late_sql_failure",
    ] {
        let mut bad = records.clone();
        match case {
            "version" => bad[0]["version"] = 2.into(),
            "owner" => bad[1]["thread"] = 999.into(),
            "kind" => bad[0]["threads"][1]["kind"] = "sub".into(),
            "parent" => bad[0]["threads"][1]["parent"][1] = 999.into(),
            "cycle" => bad[0]["threads"][1]["parent"][0] = 2.into(),
            "tag" => bad[0]["annotations"]["tag"] = " unnormalized ".into(),
            "thread_tag" => bad[0]["threads"][1]["tag"] = " unnormalized ".into(),
            "duplicate" => bad[2]["entry"]["id"] = bad[1]["entry"]["id"].clone(),
            "entry_parent" => bad[2]["entry"]["parent_id"] = "missing".into(),
            // Valid codec shape, but outside SQLite's numeric range. Earlier
            // thread inserts and the session insert must roll back too.
            "late_sql_failure" => {
                bad[0]["threads"][1]["kind"] = "sub".into();
                bad[0]["threads"][1]["agent"] = u64::MAX.into();
                bad[2]["entry"]["thread"] = "subagent".into();
                bad[2]["entry"]["agent_id"] = u64::MAX.into();
            }
            _ => unreachable!(),
        }
        let text: String = bad
            .iter()
            .map(|v| serde_json::to_string(v).unwrap() + "\n")
            .collect();
        std::fs::write(&file, text).unwrap();
        let error = target.import_jsonl(&file).unwrap_err();
        if case == "late_sql_failure" {
            assert!(matches!(error, SessionError::Sqlite(_)), "{error}");
        }
        assert!(!target.in_database(&id).unwrap(), "{case}");
        assert!(target.branches(&id).unwrap().is_empty(), "{case}");
    }
    // The failed imports did not reserve the identity or leave any structure.
    std::fs::write(&file, original).unwrap();
    target.import_jsonl(&file).unwrap();
    assert_eq!(threads(&target, &id), threads(&source, &id));
}

#[test]
fn plain_jsonl_and_annotation_sidecars_still_import() {
    let root = tempfile::tempdir().unwrap();
    let source = project(root.path(), "source");
    let target = project(root.path(), "target");
    let (id, file) = legacy_session(&source, "legacy prompt");
    let meta = file.parent().unwrap().join("meta");
    std::fs::create_dir_all(&meta).unwrap();
    std::fs::write(meta.join(format!("{id}.tag")), "legacy label\n").unwrap();
    std::fs::write(meta.join(format!("{id}.archived")), "").unwrap();
    let entries = aj_session::read_jsonl(&file).unwrap();
    target.import_jsonl(&file).unwrap();
    assert_eq!(
        serde_json::to_value(target.read_entries(&id).unwrap()).unwrap(),
        serde_json::to_value(entries).unwrap()
    );
    assert_eq!(
        target.read_tag(&id).unwrap().as_deref(),
        Some("legacy label")
    );
    assert!(target.read_archived(&id).unwrap());
}

#[test]
fn truncated_versioned_files_are_not_repaired_as_legacy_drafts() {
    let root = tempfile::tempdir().unwrap();
    let source = project(root.path(), "source");
    let target = project(root.path(), "target");
    let mut log = SessionLog::create(&source).unwrap();
    append(&mut log, "first");
    append(&mut log, "second");
    let id = log.session_id().to_owned();
    let file = source.export_jsonl(&id, target.sessions_dir()).unwrap();
    let complete = std::fs::read_to_string(&file).unwrap();
    let prefix = complete
        .lines()
        .take(2)
        .map(|line| line.to_string() + "\n")
        .collect::<String>();
    for damaged in [
        r#"{"format":"aj-session","version":"#.to_string(),
        r#"{"\u0066ormat":"aj-session","version":"#.to_string(),
        prefix,
    ] {
        std::fs::write(&file, &damaged).unwrap();
        assert!(target.import_jsonl(&file).is_err());
        assert!(
            SessionLog::resume(&target, &id).is_err(),
            "damaged export became a draft: {damaged}"
        );
        assert!(!target.in_database(&id).unwrap());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), damaged);
    }
}

#[test]
fn interchange_preserves_accepted_legacy_subagent_roots_and_root_metadata() {
    let root = tempfile::tempdir().unwrap();
    let source = project(root.path(), "source");
    let target = project(root.path(), "target");
    let entry = aj_session::LogEntry {
        id: "sub-root".into(),
        parent_id: None,
        timestamp: None,
        thread: aj_session::ThreadKind::Sub,
        agent_id: Some(1),
        entry: message("legacy child"),
    };
    let meta = aj_session::LogEntry {
        id: "meta".into(),
        parent_id: Some(entry.id.clone()),
        timestamp: None,
        thread: aj_session::ThreadKind::Meta,
        agent_id: None,
        entry: LogEntryKind::Context {
            context: aj_session::SessionContext {
                system_prompt: None,
                files: Vec::new(),
                skills: Vec::new(),
            },
        },
    };
    let file = root.path().join("legacy-sub.jsonl");
    std::fs::write(
        &file,
        format!(
            "{}\n{}\n",
            serde_json::to_string(&entry).unwrap(),
            serde_json::to_string(&meta).unwrap()
        ),
    )
    .unwrap();
    let id = source
        .import_jsonl(&file)
        .expect("the legacy importer accepts this topology");
    let exported = source.export_jsonl(&id, &root.path().join("out")).unwrap();
    target.import_jsonl(&exported).unwrap();
    assert_eq!(threads(&source, &id), threads(&target, &id));
    assert_eq!(
        serde_json::to_value(source.read_entries(&id).unwrap()).unwrap(),
        serde_json::to_value(target.read_entries(&id).unwrap()).unwrap()
    );
}
