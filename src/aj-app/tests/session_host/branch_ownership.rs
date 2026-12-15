//! Inherited transcripts are readable, but only the spawning Main owns a run.

use super::interruptions::{held, held_over, next};
use super::sub_agents::said;
use super::*;

async fn inherited_controls_are_refused(h: &Harness, address: &ThreadAddress) {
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
        let result = h.host.thread_command(address, action).await;
        assert!(
            matches!(result, Err(HostError::Conflict { .. })),
            "{result:?}"
        );
    }
    let handles = h.host.thread_local_handles(address).await.unwrap();
    assert!(handles.registry.ids().is_empty());
    let history = Client::attach_branch(&h.host, address).await;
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
    assert!(
        child
            .cache_key
            .as_deref()
            .is_some_and(|key| key.ends_with(":sub:1"))
    );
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
    let source = branch_address(&fork.host, &session).await;
    let later = {
        let log = handles.log.lock().await;
        let all = log.all();
        let later = all.entries_in_order().into_iter().find(|entry| {
            entry.agent_id.is_none()
                && matches!(&entry.entry, aj_session::LogEntryKind::Message { message }
                    if matches!(message.as_stored_wire(), Some(aj_models::types::Message::User(user))
                        if serde_json::to_string(user).unwrap().contains("later original prompt")))
        }).expect("later prompt was committed while Main waited").id.clone();
        later
    };
    drop(handles);
    let alternative = fork_with_prompt(
        &fork.host,
        &source,
        ForkPoint::Before(later),
        Default::default(),
        "independent fork question",
    )
    .await;
    inherited_controls_are_refused(&fork, &alternative).await;

    let mut client = Client::attach_branch(&fork.host, &alternative).await;
    let main = next(&mut requests).await;
    assert_eq!(
        main.cache_key,
        Some(format!("{session}:thread:{}", alternative.thread))
    );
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
    inherited_controls_are_refused(&active, &alternative).await;
    assert!(
        requests.try_recv().is_err(),
        "opening a stored fork resumes nothing"
    );
    let mut client = Client::attach_branch(&active.host, &alternative).await;
    branch_prompt(&active.host, &alternative, "another fork question").await;
    let main = next(&mut requests).await;
    assert_eq!(
        main.cache_key,
        Some(format!("{session}:thread:{}", alternative.thread))
    );
    main.answer(finalized_text_message("another independent answer"));
    client.pump_until_idle().await;
    let mut client = Client::attach_branch(&active.host, &source).await;
    assert!(
        requests.try_recv().is_err(),
        "opening the owner starts nothing"
    );
    active
        .host
        .thread_command(&source, Command::Continue)
        .await
        .unwrap();
    let child = next(&mut requests).await;
    assert!(
        child
            .cache_key
            .as_deref()
            .is_some_and(|key| key.ends_with(":sub:1"))
    );
    assert!(said(&child).contains(&"investigate original evidence".to_owned()));
    assert!(requests.try_recv().is_err(), "parent waits for its report");
    child.answer(finalized_text_message("unique original evidence report"));
    let parent = next(&mut requests).await;
    assert_eq!(
        parent.cache_key,
        Some(format!("{session}:thread:{}", source.thread))
    );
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
            .thread_command(&source, Command::Continue)
            .await
            .is_err()
    );
    assert!(
        requests.try_recv().is_err(),
        "no duplicate assignment execution"
    );

    let fork_history = Client::attach_branch(&active.host, &alternative).await;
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
