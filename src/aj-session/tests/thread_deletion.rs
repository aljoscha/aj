use aj_agent::{
    events::{AgentId, AgentSettings},
    message::AgentMessage,
};
use aj_models::types::{Message, UserMessage};
use aj_session::{LogEntryKind, ProjectSessions, SessionError, SessionLock, SessionLog};

fn message(text: &str) -> LogEntryKind {
    LogEntryKind::Message {
        message: AgentMessage::wire(Message::User(UserMessage::text(text))),
    }
}

#[test]
fn draft_and_original_have_one_writer_but_forks_are_independent() {
    let dir = tempfile::tempdir().unwrap();
    let store = ProjectSessions::new(dir.path().into());
    let mut log = SessionLog::create(&store).unwrap();
    let id = log.session_id().to_owned();
    let acquire = |key: &str, host| SessionLock::try_acquire(&store, key, host).unwrap();
    let draft = acquire(&id, "first").unwrap();
    let point = log.append(AgentId::Main, message("point")).unwrap().id;
    let original = log.current_branch_id().unwrap().to_string();
    assert!(acquire(&original, "other").is_none());
    let fork = log
        .fork_branch(&point, vec![message("fork")], None)
        .unwrap()
        .to_string();
    let sibling = acquire(&fork, "second").unwrap();
    assert!(acquire(&fork, "other").is_none());
    assert_eq!(
        SessionLock::holder(&store, &original).unwrap().host_id,
        "first"
    );
    drop(draft);
    assert!(SessionLock::is_held(&store, &id).unwrap());
    assert_eq!(SessionLock::holder(&store, &id).unwrap().host_id, "second");
    assert!(acquire(&id, "all").is_none());
    assert!(
        !SessionLock::is_held(&store, &original).unwrap(),
        "partial claim released"
    );
    drop(sibling);
    let _all = acquire(&id, "all").unwrap();
    assert!(acquire(&fork, "other").is_none());
    assert!(acquire(&original, "other").is_none());
}

#[test]
fn deletion_preserves_only_the_frozen_prefix_while_a_sibling_writes() {
    let dir = tempfile::tempdir().unwrap();
    let store = ProjectSessions::new(dir.path().into());
    let mut log = SessionLog::create(&store).unwrap();
    let id = log.session_id().to_owned();
    let _lock = SessionLock::try_acquire(&store, &id, "first")
        .unwrap()
        .unwrap();
    let anchor = log.append(AgentId::Main, message("anchor")).unwrap().id;
    let original = log.current_branch_id().unwrap();
    let settings = AgentSettings {
        context_window: 0,
        provider: "anthropic".to_string(),
        model_id: "claude-x".to_string(),
        thinking: "high".to_string(),
        thinking_display: String::new(),
        speed: "fast".to_string(),
        verbosity: "high".to_string(),
    };
    log.append_subagent_spawn(
        1,
        anchor.clone(),
        "task",
        "agent",
        None,
        true,
        &settings,
        false,
    )
    .unwrap();
    let before = log.append(AgentId::Sub(1), message("before")).unwrap().id;
    let point = log.append(AgentId::Main, message("point")).unwrap().id;
    let late = log.append(AgentId::Sub(1), message("after")).unwrap().id;
    let fork = log
        .fork_branch(&point, vec![message("fork")], None)
        .unwrap();
    let _sibling = SessionLock::try_acquire(&store, &fork.to_string(), "second")
        .unwrap()
        .unwrap();
    let mut sibling = SessionLog::resume_branch(&store, &id, fork).unwrap();
    let mut stale = SessionLog::fork_source(&store, &id, original).unwrap();
    let preview = store.delete(&id, Some(original), None).unwrap();
    assert_eq!((preview.entries, preview.agents), (1, 0));
    let during = sibling.append(AgentId::Main, message("during")).unwrap().id;
    store.delete(&id, Some(original), Some(&preview)).unwrap();
    assert!(
        stale
            .fork_branch(&point, vec![message("stale")], None)
            .is_err(),
        "an anchor retained for history must not resurrect its source"
    );
    assert!(
        SessionLock::try_acquire(&store, &fork.to_string(), "other")
            .unwrap()
            .is_none()
    );
    let after = sibling.append(AgentId::Main, message("after")).unwrap().id;
    let entries = store.read_entries(&id).unwrap();
    for kept in [anchor, before, point, during, after] {
        assert!(entries.iter().any(|e| e.id == kept));
    }
    assert!(!entries.iter().any(|e| e.id == late));
}

#[test]
fn a_new_fork_invalidates_whole_session_deletion_even_after_locking() {
    let dir = tempfile::tempdir().unwrap();
    let store = ProjectSessions::new(dir.path().into());
    let mut log = SessionLog::create(&store).unwrap();
    let id = log.session_id().to_owned();
    let point = log.append(AgentId::Main, message("point")).unwrap().id;
    let _all = SessionLock::try_acquire(&store, &id, "first")
        .unwrap()
        .unwrap();
    let plan = store.delete(&id, None, None).unwrap();
    log.fork_branch(&point, vec![message("fork")], None)
        .unwrap();
    assert!(matches!(
        store.delete(&id, None, Some(&plan)),
        Err(SessionError::DeletionConflict(_))
    ));
    assert_eq!(store.user_threads(&id).unwrap().unwrap().len(), 2);
}
