//! Inherited transcripts are readable, but only the spawning Main owns a run.

use super::interruptions::{command, held, held_over, next};
use super::sub_agents::said;
use super::*;

fn head(target: HeadTarget) -> Command {
    Command::Head {
        target,
        changes: Default::default(),
    }
}

async fn inherited_controls_are_refused(h: &Harness, session: &str) {
    for action in [
        Command::Cancel {
            agent: AgentId::Sub(1),
        },
        Command::KillAgent {
            agent: AgentId::Sub(1),
        },
        Command::Prompt {
            agent: AgentId::Sub(1),
            content: vec![UserContent::text("do not deliver this")],
        },
        Command::Steer {
            agent: AgentId::Sub(1),
            text: "do not steer this".into(),
        },
        Command::Settings(SettingsChange {
            agent: AgentId::Sub(1),
            persist: PersistAction::None,
            axis: SettingsAxis::Thinking(Some(aj_models::ThinkingConfig::High)),
        }),
    ] {
        let result = h.host.command(session, action).await;
        assert!(
            matches!(result, Err(HostError::Conflict { .. })),
            "{result:?}"
        );
    }
    let handles = h.host.local_handles(session).await.unwrap();
    assert!(handles.registry.ids().is_empty());
    let history = Client::attach(&h.host, session).await;
    // History retains the spawn even though runtime ownership does not.
    sub_box(&history.canonical(), 1);
}

async fn fork_with_unfinished_assignment(reopen_fork: bool) {
    let (h, mut requests) = held();
    let session = h.create().await;
    h.prompt(&session, "delegate original evidence").await;
    next(&mut requests).await.answer(calling(
        "delegating",
        "original",
        "agent",
        serde_json::json!({"task": "investigate original evidence"}),
    ));
    let child = next(&mut requests).await;
    assert_eq!(child.cache_key, Some(format!("{session}:sub:1")));
    h.host.shutdown().await;

    // A later prompt is stored on the original Main, which still waits for
    // its recovered assignment. It supplies a fork point after the spawn.
    let (original, mut requests) = held_over(&h);
    original.prompt(&session, "later original prompt").await;
    assert!(
        requests.try_recv().is_err(),
        "original Main waits for its child"
    );
    original.host.shutdown().await;
    let (fork, mut requests) = held_over(&original);
    let handles = fork.host.local_handles(&session).await.unwrap();
    let (later, original_tip) = {
        let log = handles.log.lock().await;
        let all = log.all();
        let later = all.entries_in_order().into_iter().find(|entry| {
            entry.agent_id.is_none()
                && matches!(&entry.entry, aj_session::LogEntryKind::Message { message }
                    if matches!(message.as_stored_wire(), Some(aj_models::types::Message::User(user))
                        if serde_json::to_string(user).unwrap().contains("later original prompt")))
        }).expect("later prompt was committed while Main waited").id.clone();
        (later, log.head().cloned().unwrap())
    };
    drop(handles);
    command(&fork, &session, head(HeadTarget::Before(later))).await;
    inherited_controls_are_refused(&fork, &session).await;
    assert!(requests.try_recv().is_err(), "a draft fork resumes nothing");

    let mut client = Client::attach(&fork.host, &session).await;
    fork.prompt(&session, "independent fork question").await;
    let main = next(&mut requests).await;
    assert_ne!(main.cache_key, Some(format!("{session}:sub:1")));
    assert!(said(&main).contains(&"independent fork question".to_owned()));
    assert!(requests.try_recv().is_err(), "no inherited child inference");
    main.answer(finalized_text_message("independent fork answer"));
    client.pump_until_idle().await;

    let (active, mut requests) = if reopen_fork {
        fork.host.shutdown().await;
        held_over(&fork)
    } else {
        (fork, requests)
    };
    inherited_controls_are_refused(&active, &session).await;
    assert!(
        requests.try_recv().is_err(),
        "opening a stored fork resumes nothing"
    );
    let mut client = Client::attach(&active.host, &session).await;
    active.prompt(&session, "another fork question").await;
    let main = next(&mut requests).await;
    assert_ne!(main.cache_key, Some(format!("{session}:sub:1")));
    main.answer(finalized_text_message("another independent answer"));
    client.pump_until_idle().await;
    let fork_tip = active.host.tree(&session).await.unwrap().head.unwrap();

    command(&active, &session, head(HeadTarget::Entry(original_tip))).await;
    let mut client = Client::attach(&active.host, &session).await;
    assert!(
        requests.try_recv().is_err(),
        "switching alone starts nothing"
    );
    command(&active, &session, Command::Continue).await;
    let child = next(&mut requests).await;
    assert_eq!(child.cache_key, Some(format!("{session}:sub:1")));
    assert!(said(&child).contains(&"investigate original evidence".to_owned()));
    assert!(requests.try_recv().is_err(), "parent waits for its report");
    child.answer(finalized_text_message("unique original evidence report"));
    let parent = next(&mut requests).await;
    assert_ne!(parent.cache_key, Some(format!("{session}:sub:1")));
    assert_eq!(
        said(&parent)
            .iter()
            .filter(|text| text.contains("unique original evidence report"))
            .count(),
        1
    );
    parent.answer(finalized_text_message("original assignment completed"));
    client.pump_until_idle().await;
    assert!(
        active
            .host
            .command(&session, Command::Continue)
            .await
            .is_err()
    );
    assert!(
        requests.try_recv().is_err(),
        "no duplicate assignment execution"
    );

    command(&active, &session, head(HeadTarget::Entry(fork_tip))).await;
    let fork_history = Client::attach(&active.host, &session).await;
    let state = fork_history.canonical();
    let main = &state.agent(AgentId::Main).unwrap().entries;
    assert!(
        !main.iter().any(|entry| matches!(entry,
        aj_app::test_support::CanonicalEntry::TaskNotification { body, .. }
            if body.contains("unique original evidence report"))),
        "the report belongs to the originating Main, not the fork"
    );
    // The inherited child box may show the newer report. It is not a snapshot.
    sub_box(&state, 1);
    active.host.shutdown().await;
}

#[tokio::test]
async fn a_fork_inherits_history_not_an_unfinished_assignment() {
    fork_with_unfinished_assignment(false).await;
}

#[tokio::test]
async fn a_stored_fork_reopens_without_owning_the_inherited_assignment() {
    fork_with_unfinished_assignment(true).await;
}
