use aj_agent::{events::AgentId, message::AgentMessage};
use aj_models::types::{Message, UserMessage};
use aj_session::{LogEntryKind, ProjectSessions, SessionLog};

fn message(text: &str) -> LogEntryKind {
    LogEntryKind::Message {
        message: AgentMessage::wire(Message::User(UserMessage::text(text))),
    }
}

#[test]
fn the_selected_position_freezes_inherited_runs_even_when_forking_later() {
    let root = tempfile::tempdir().unwrap();
    let store = ProjectSessions::new(root.path().join("sessions"));
    let mut origin = SessionLog::create(&store).unwrap();
    let session = origin.session_id().to_owned();
    let parent = origin
        .append(AgentId::Main, message("delegate"))
        .unwrap()
        .id;
    let original = origin.current_branch_id().unwrap();
    let first = origin
        .start_run(1, parent.clone(), message("already visible"))
        .unwrap()
        .id;
    let point = origin
        .append(AgentId::Main, message("fork here"))
        .unwrap()
        .id;
    let late = origin.append(AgentId::Sub(1), message("later")).unwrap().id;
    // Its parent was already present, but this run did not exist at the cut.
    origin
        .start_run(2, parent, message("second agent"))
        .unwrap();
    let fork = origin
        .fork_branch(&point, vec![message("fork")], None)
        .unwrap();
    let mut child = SessionLog::resume_branch(&store, &session, fork).unwrap();
    assert_eq!(child.max_agent_id(), Some(1));
    assert_eq!(origin.max_agent_id(), Some(2));
    assert!(!child.owns_sub_agent(1));
    let check = |log: &SessionLog| {
        let sub = AgentId::Sub(1);
        let read = log.client_read();
        let block = read.block(None).unwrap();
        let after = read.block(Some(0)).unwrap();
        let page = read.page(sub, read.last_seq() + 1, 100).unwrap();
        for entries in [block.entries, after.entries, page.entries] {
            let ids: Vec<_> = entries
                .entries
                .iter()
                .filter(|row| row.entry.agent() == Some(sub))
                .map(|row| &row.entry.id)
                .collect();
            assert_eq!(ids, [&first]);
        }
        let snapshot = log.branch(sub).unwrap();
        assert_eq!(snapshot.latest_leaf(sub).as_ref(), Some(&first));
        assert!(!snapshot.contains(&late));
        let history = snapshot.agent_branch(sub).unwrap();
        assert_eq!(history.message_count(), 1);
    };
    check(&child);
    let at = child.head().unwrap().clone();
    child
        .start_run(2, at, message("local second agent"))
        .unwrap();
    origin.append(AgentId::Sub(1), message("more")).unwrap();
    check(&child);
    drop(origin);
    let deletion = store.delete(&session, Some(original), None).unwrap();
    store
        .delete(&session, Some(original), Some(&deletion))
        .unwrap();
    child
        .append(AgentId::Main, message("after deletion"))
        .unwrap();
    check(&child);
    drop(child);
    let reopened = SessionLog::resume_branch(&store, &session, fork).unwrap();
    assert_eq!(reopened.max_agent_id(), Some(2));
    check(&reopened);
}
