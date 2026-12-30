use aj_agent::{events::AgentId, message::AgentMessage};
use aj_models::types::{Message, UserMessage};
use aj_session::{LogEntryKind, ProjectSessions, ThreadLog, TurnState, WriterLock};

const ID: &str = "2000-01-01-00-00-00-001";

#[test]
fn legacy_subagent_root_does_not_steal_mains_name() {
    let root = tempfile::tempdir().unwrap();
    let source = ProjectSessions::new(root.path().join("source"));
    let target = ProjectSessions::new(root.path().join("target"));
    let mut log = ThreadLog::create(&source).unwrap();
    for text in ["legacy child", "original Main"] {
        log.append(
            AgentId::Main,
            LogEntryKind::Message {
                message: AgentMessage::wire(Message::User(UserMessage::text(text))),
            },
        )
        .unwrap();
    }
    let id = log.session_id().to_owned();
    let file = source
        .export_jsonl(&id, &root.path().join("export"))
        .unwrap();
    let mut records: Vec<serde_json::Value> = std::fs::read_to_string(&file)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    records[0]["version"] = 1.into();
    records[0].as_object_mut().unwrap().remove("session");
    records[0]["annotations"]["tag"] = "visible".into();
    records[0]["threads"] = serde_json::json!([
        {"id": 1, "kind": "sub", "agent": 1, "parent": null, "tag": "child name", "archived": false},
        {"id": 2, "kind": "main", "agent": null, "parent": [1,1], "tag": "hidden Main", "archived": false}
    ]);
    records[1]["thread"] = 1.into();
    records[1]["entry"]["thread"] = "subagent".into();
    records[1]["entry"]["agent_id"] = 1.into();
    records[2]["thread"] = 2.into();
    let bytes: String = records.iter().map(|record| format!("{record}\n")).collect();
    std::fs::write(&file, bytes).unwrap();
    target.import_jsonl(&file).unwrap();
    let main = target.thread_summaries(&id).unwrap()[0].id;
    assert_eq!(
        target.read_thread_tag(&id, main).unwrap().as_deref(),
        Some("visible")
    );
    assert_eq!(target.read_tag(&id).unwrap().as_deref(), Some("visible"));
    target
        .write_thread_tag(&id, main, Some("renamed Main"))
        .unwrap();
    assert_eq!(
        target.read_tag(&id).unwrap().as_deref(),
        Some("renamed Main")
    );
    target.write_tag(&id, Some("Main projection")).unwrap();
    assert_eq!(
        target.read_thread_tag(&id, main).unwrap().as_deref(),
        Some("Main projection")
    );
    let exported = target
        .export_jsonl(&id, &root.path().join("roundtrip"))
        .unwrap();
    let bytes = std::fs::read_to_string(exported).unwrap();
    let header: serde_json::Value = serde_json::from_str(bytes.lines().next().unwrap()).unwrap();
    assert_eq!(header["threads"][0]["tag"], "child name");
    assert_eq!(header["threads"][1]["tag"], "Main projection");
}

#[test]
fn old_export_names_follow_visible_session_tag_precedence() {
    for (visible, hidden, expected) in [
        (Some("visible"), Some("hidden"), Some("visible")),
        (None, Some("hidden"), Some("hidden")),
        (Some("visible"), None, Some("visible")),
        (None, None, None),
    ] {
        let root = tempfile::tempdir().unwrap();
        let store = ProjectSessions::new(root.path().join("sessions"));
        let source = root.path().join(format!("{ID}.jsonl"));
        let header = serde_json::json!({
            "format": "aj-session", "version": 1, "entry_count": 0,
            "annotations": { "tag": visible, "archived": true },
            "threads": [{ "id": 71, "kind": "main", "agent": null,
                "parent": null, "tag": hidden, "archived": false }]
        });
        std::fs::write(&source, format!("{header}\n")).unwrap();
        let id = store.import_jsonl(&source).unwrap();
        let branches = store.thread_summaries(&id).unwrap();
        assert_eq!(branches.len(), 1);
        assert_eq!(branches[0].tag.as_deref(), expected);
        assert_eq!(store.read_tag(&id).unwrap().as_deref(), expected);
        assert!(store.read_archived(&id).unwrap());
        let exported = store
            .export_jsonl(&id, &root.path().join("export"))
            .unwrap();
        let data = std::fs::read_to_string(exported).unwrap();
        let header: serde_json::Value = serde_json::from_str(data.lines().next().unwrap()).unwrap();
        assert!(header["annotations"].get("tag").is_none());
        assert_eq!(header["threads"][0]["tag"], serde_json::json!(expected));
    }
}

#[test]
fn resolving_a_legacy_file_requires_explicit_migration() {
    let root = tempfile::tempdir().unwrap();
    let store = ProjectSessions::new(root.path().join("sessions"));
    let meta = store.sessions_dir().join("meta");
    std::fs::create_dir_all(&meta).unwrap();
    let (id, _) = aj_session::jsonl_session(&store, |log| {
        log.append(
            AgentId::Main,
            LogEntryKind::Message {
                message: AgentMessage::wire(Message::User(UserMessage::text(
                    "first durable action",
                ))),
            },
        )
        .unwrap();
    });
    std::fs::write(meta.join(format!("{id}.tag")), "stored name\n").unwrap();
    {
        let _lock = WriterLock::try_acquire(&store, &id, "test")
            .unwrap()
            .unwrap();
        assert!(store.user_threads(&id).unwrap().is_none());
        assert!(!store.in_database(&id).unwrap());
    }
    store.migrate_jsonl(&id).unwrap();
    let _lock = WriterLock::try_acquire(&store, &id, "test")
        .unwrap()
        .unwrap();
    assert!(!store.user_threads(&id).unwrap().unwrap().is_empty());
    assert_eq!(store.read_tag(&id).unwrap().as_deref(), Some("stored name"));
}

#[test]
fn resolving_stored_target_does_not_settle_its_open_turn() {
    let root = tempfile::tempdir().unwrap();
    let store = ProjectSessions::new(root.path().join("sessions"));
    let mut log = ThreadLog::create(&store).unwrap();
    log.append(
        AgentId::Main,
        LogEntryKind::Message {
            message: AgentMessage::wire(Message::User(UserMessage::text("unanswered"))),
        },
    )
    .unwrap();
    let id = log.session_id().to_owned();
    log.set_turn(AgentId::Main, TurnState::Working).unwrap();
    let before = serde_json::to_value(store.read_entries(&id).unwrap()).unwrap();
    assert!(store.thread_summaries(&id).unwrap()[0].has_open_turn);
    let _lock = WriterLock::try_acquire(&store, &id, "test")
        .unwrap()
        .unwrap();
    assert!(!store.user_threads(&id).unwrap().unwrap().is_empty());
    assert!(store.thread_summaries(&id).unwrap()[0].has_open_turn);
    assert_eq!(
        serde_json::to_value(store.read_entries(&id).unwrap()).unwrap(),
        before
    );
}
