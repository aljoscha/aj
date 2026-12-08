//! How a prompt is accepted: stored before the command is answered. For
//! an idle agent it is stored as a message of its thread by the turn it
//! starts. For a busy one it is saved as the agent's pending input, which a
//! turn takes later.
//!
//! The claims are about what the store holds when the command answers and
//! what a later host does with it, so they are asserted on the store, on
//! the provider's requests and on the frames a client gets.

use super::interruptions::{Inference, command, held, held_over, next};
use super::sub_agents::{crashed, said};
use super::*;
use aj_models::types::Message;
use tokio::sync::mpsc::UnboundedReceiver;

/// A held host with one finished turn, so the session is stored and its
/// main agent is idle on a thread.
async fn idle_after_a_turn() -> (Harness, UnboundedReceiver<Inference>, String) {
    let (harness, mut requests) = held();
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "first").await;
    next(&mut requests)
        .await
        .answer(finalized_text_message("done"));
    client.pump_until_idle().await;
    (harness, requests, session)
}

/// The session's pending inputs as the database holds them, one row
/// each, read from the database and not from what the host holds.
fn saved_input(harness: &Harness, session: &str) -> Vec<String> {
    let rows = harness.persistence.stored_rows(session).into_iter();
    let input = |row: &String| row.starts_with("pending ") && !row.contains(" task_notification ");
    rows.filter(input).collect()
}

/// The text of every stored user message of the main thread.
fn stored_prompts(harness: &Harness, session: &str) -> Vec<String> {
    let stored = harness.stored(session);
    let records = stored.as_array().expect("records").iter();
    records
        .filter(|record| record["message"]["role"] == "user")
        .map(|record| {
            record["message"]["content"][0]["text"]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        })
        .collect()
}

fn queue_updates(frames: &[Frame]) -> usize {
    let update = |event: &&AgentEvent| matches!(event, AgentEvent::QueueUpdate { .. });
    events(frames).iter().filter(update).count()
}

async fn no_turn_starts(requests: &mut UnboundedReceiver<Inference>) {
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(requests.try_recv().is_err(), "no turn starts");
}

/// A prompt to an idle agent is acknowledged once it is stored as a
/// message of its thread. It is never pending, and a client sees a
/// transcript message and never a queued one.
#[tokio::test]
async fn an_idle_prompt_is_stored_before_it_is_acknowledged() {
    let (harness, mut requests, session) = idle_after_a_turn().await;
    let mut client = Client::attach(&harness.host, &session).await;

    // Its turn waits for the provider, so the store is read with nothing
    // after the prompt.
    let writes = harness.persistence.committed_writes();
    harness.prompt(&session, "saved").await;
    assert_eq!(stored_prompts(&harness, &session), ["first", "saved"]);
    assert_eq!(harness.persistence.committed_writes(), writes + 1);
    assert!(saved_input(&harness, &session).is_empty());
    let handles = harness.host.local_handles(&session).await.unwrap();
    assert_eq!(queued_kind(&handles.journal, AgentId::Main), None);

    let inference = next(&mut requests).await;
    assert_eq!(said(&inference).last().map(String::as_str), Some("saved"));
    inference.answer(finalized_text_message("done"));
    let frames = client.pump_until_idle().await;
    assert_eq!(queue_updates(&frames), 0, "it was never queued");
    assert_eq!(stored_prompts(&harness, &session), ["first", "saved"]);
    // A prompt and its answer are two commits.
    assert_eq!(harness.persistence.committed_writes(), writes + 2);

    // At a fork point a prompt the store refuses is refused, and creates
    // no branch. The fork point is still there for one that can be saved.
    let (root, tip) = root_and_head(&harness, &session).await;
    harness.persistence.refuse_sqlite_entry_writes(true);
    // Head-only switches write nothing, even while entry writes are refused.
    for entry in [&root, &tip, &root] {
        switch_to(&harness, &session, entry, false).await;
    }
    let stored = harness.stored(&session);
    let refused = harness.host.command(&session, prompt("forked")).await;
    let said = refused.expect_err("the save was refused").to_string();
    assert!(said.contains("the prompt could not be saved"), "{said}");
    harness.persistence.refuse_sqlite_entry_writes(false);
    client.pump_until_idle().await;
    assert_eq!(harness.stored(&session), stored);
    assert_eq!(queued_kind(&handles.journal, AgentId::Main), None);
    {
        let log = handles.log.lock().await;
        assert!(log.is_draft(), "no fork was created");
        assert_eq!(log.head(), Some(&root));
    }
    harness.prompt(&session, "forked").await;
    next(&mut requests)
        .await
        .answer(finalized_text_message("done"));
    client.pump_until_idle().await;
    assert!(!handles.log.lock().await.is_draft());
    assert_eq!(
        stored_prompts(&harness, &session),
        ["first", "saved", "forked"]
    );
    let stored = harness.stored(&session);
    let forked = stored
        .as_array()
        .unwrap()
        .iter()
        .find(|record| record["message"]["content"][0]["text"] == "forked")
        .unwrap();
    assert_eq!(forked["parent_id"], root.as_str());
    drop(handles);
    harness.host.shutdown().await;
}

/// What a later host does with a prompt that was acknowledged and whose
/// turn got no answer: the prompt is in the transcript, nothing is pending
/// and no turn starts. The turn reads as interrupted, Continue resumes it
/// with the user messages `context` and no second copy of the prompt. The
/// finished turn has nothing to continue, on this host or on a third.
async fn continued_once_by(
    revived: Harness,
    mut requests: UnboundedReceiver<Inference>,
    session: &str,
    context: &[&str],
) {
    let prompts = stored_prompts(&revived, session);
    assert_eq!(prompts.last().map(String::as_str), context.last().copied());
    assert!(saved_input(&revived, session).is_empty());
    let mut client = Client::attach(&revived.host, session).await;
    assert!(
        client
            .chat
            .queue()
            .queues
            .iter()
            .all(|queue| { queue.steering.is_empty() && queue.follow_up.is_empty() })
    );
    no_turn_starts(&mut requests).await;

    command(&revived, session, Command::Continue).await;
    let inference = next(&mut requests).await;
    let asked: Vec<_> = inference
        .context
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::User(user) => Some(user.content.clone()),
            _ => None,
        })
        .collect();
    // The prompts, then what the model is told about the interruption.
    assert_eq!(asked.len(), context.len() + 1, "{asked:?}");
    inference.answer(finalized_text_message("done"));
    assert_eq!(assistant_text(&client.pump_until_idle().await), "done");
    assert_eq!(stored_prompts(&revived, session), prompts);
    let nothing = revived.host.command(session, Command::Continue).await;
    assert!(
        matches!(nothing, Err(HostError::Conflict { .. })),
        "{nothing:?}"
    );
    drop(client);
    revived.host.shutdown().await;

    let third = revived.revive(Vec::new());
    let nothing = third.host.command(session, Command::Continue).await;
    assert!(
        matches!(nothing, Err(HostError::Conflict { .. })),
        "{nothing:?}"
    );
    assert_eq!(stored_prompts(&third, session), prompts);
    third.host.shutdown().await;
}

/// A host that dies after it acknowledged a prompt to an idle agent leaves
/// the prompt stored as it was sent, attachment included, and its turn
/// interrupted.
async fn an_acknowledged_idle_prompt_survives_a_crash(content: Vec<UserContent>) {
    let (harness, _requests, session) = idle_after_a_turn().await;
    let sent = Command::Prompt {
        agent: AgentId::Main,
        content: content.clone(),
    };
    command(&harness, &session, sent).await;
    let (revived, requests, _store) = crashed(harness, &session).await;

    let stored = revived.stored(&session);
    let last_prompt = stored
        .as_array()
        .unwrap()
        .iter()
        .rfind(|record| record["message"]["role"] == "user");
    assert_eq!(
        last_prompt.unwrap()["message"]["content"],
        serde_json::to_value(&content).unwrap()
    );
    let text = match &content[0] {
        UserContent::Text(text) => text.text.clone(),
        other => panic!("a prompt that starts with text: {other:?}"),
    };
    continued_once_by(revived, requests, &session, &["first", &text]).await;
}

#[tokio::test]
async fn an_acknowledged_idle_prompt_is_continued_once_after_a_crash() {
    an_acknowledged_idle_prompt_survives_a_crash(vec![UserContent::text("survives")]).await;
}

#[tokio::test]
async fn an_acknowledged_idle_prompt_keeps_its_attachment_across_a_crash() {
    let content = vec![
        UserContent::text("what is this"),
        UserContent::image("aGVsbG8=", "image/png"),
    ];
    an_acknowledged_idle_prompt_survives_a_crash(content).await;
}

/// The system prompt's entry and the main agent's head, as the host of
/// `session` holds them.
async fn root_and_head(harness: &Harness, session: &str) -> (String, String) {
    let handles = harness.host.local_handles(session).await.unwrap();
    let log = handles.log.lock().await;
    let root = log.system_prompt_id().cloned().expect("a root");
    (root, log.head().cloned().expect("a head"))
}

/// Switch the head of `session` to `entry`, setting the thinking effort
/// when `change` says so. That is an entry the switch writes.
async fn switch_to(harness: &Harness, session: &str, entry: &str, change: bool) {
    let mut changes = aj_wire::BranchChanges::default();
    if change {
        changes.settings.thinking = Some("off".into());
    }
    let target = HeadTarget::Entry(entry.to_owned());
    command(harness, session, Command::Head { changes, target }).await;
}

/// The first prompt of a new session creates the session, in the
/// transaction that stores it, before it is acknowledged. A host that dies
/// then leaves a session that reopens with the prompt in its transcript.
#[tokio::test]
async fn the_first_prompt_of_a_new_session_survives_a_crash() {
    let (harness, _requests) = held();
    let session = harness.create().await;
    assert!(!harness.persistence.in_database(&session).unwrap());
    let writes = harness.persistence.committed_writes();
    harness.prompt(&session, "first").await;
    assert!(harness.persistence.in_database(&session).unwrap());
    assert_eq!(harness.persistence.committed_writes(), writes + 1);
    let created = harness.stored(&session);
    let kinds: Vec<&str> = created
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|record| record["type"].as_str())
        .collect();
    assert_eq!(kinds.first(), Some(&"system_prompt"), "{kinds:?}");
    assert!(kinds.contains(&"model_change"), "{kinds:?}");
    assert_eq!(stored_prompts(&harness, &session), ["first"]);

    let (revived, requests, _store) = crashed(harness, &session).await;
    assert_eq!(revived.stored(&session), created);
    continued_once_by(revived, requests, &session, &["first"]).await;
}

/// The first prompt at a fork point creates the branch, with the entry the
/// switch produced, in the transaction that stores it. A host that dies
/// then leaves a session that reopens on the branch, and the turn is
/// continued there.
#[tokio::test]
async fn the_first_prompt_at_a_fork_point_survives_a_crash() {
    let (harness, _requests, session) = idle_after_a_turn().await;
    let (root, tip) = root_and_head(&harness, &session).await;
    let before = harness.stored(&session);
    switch_to(&harness, &session, &root, true).await;
    let (_, draft) = root_and_head(&harness, &session).await;
    assert_ne!(draft, root, "the switch's record is read at the fork point");
    assert_eq!(harness.stored(&session), before, "and is not stored");

    let writes = harness.persistence.committed_writes();
    harness.prompt(&session, "forked").await;
    assert_eq!(harness.persistence.committed_writes(), writes + 1);
    let created = harness.stored(&session);
    let records = created.as_array().unwrap();
    assert_eq!(records.len(), before.as_array().unwrap().len() + 2);
    let change = &records[records.len() - 2];
    assert_eq!(
        (&change["type"], &change["id"]),
        (&"thinking_change".into(), &draft.clone().into())
    );
    assert_eq!(change["parent_id"], root.as_str());
    let forked = records.last().unwrap();
    assert_eq!(forked["parent_id"], draft.as_str());

    let (revived, requests, _store) = crashed(harness, &session).await;
    assert_eq!(revived.stored(&session), created);
    let (_, head) = root_and_head(&revived, &session).await;
    assert_eq!(
        Some(head.as_str()),
        forked["id"].as_str(),
        "the reopen is on the fork, not on {tip}"
    );
    // The branch's context does not hold the other thread's prompt.
    continued_once_by(revived, requests, &session, &["forked"]).await;
}

/// A fork point that is picked and left without input leaves nothing in
/// the store, whatever the switch produced: left by another switch, or by
/// the host ending.
#[tokio::test]
async fn an_abandoned_fork_point_leaves_nothing_in_the_store() {
    let (harness, _requests, session) = idle_after_a_turn().await;
    let (root, tip) = root_and_head(&harness, &session).await;
    let before = (
        harness.stored(&session),
        harness.persistence.committed_writes(),
    );
    let unchanged = |harness: &Harness| {
        (
            harness.stored(&session),
            harness.persistence.committed_writes(),
        ) == before
    };

    switch_to(&harness, &session, &root, true).await;
    assert!(unchanged(&harness), "the switch wrote");
    switch_to(&harness, &session, &tip, false).await;
    assert!(unchanged(&harness), "leaving the fork point wrote");
    assert_eq!(root_and_head(&harness, &session).await.1, tip);
    switch_to(&harness, &session, &root, true).await;
    assert!(unchanged(&harness));
    let stored = harness.stored(&session);
    harness.host.shutdown().await;

    let revived = harness.revive(Vec::new());
    assert_eq!(root_and_head(&revived, &session).await.1, tip);
    assert_eq!(revived.stored(&session), stored);
    revived.host.shutdown().await;
}

/// Which thread a reopen is on is read off what was done, not off
/// what was looked at: a switch to another thread's end stores
/// nothing, and a prompt there makes that thread the last active.
#[tokio::test]
async fn a_reopen_lands_on_the_thread_last_worked_on() {
    let (harness, mut requests, session) = idle_after_a_turn().await;
    let (root, first) = root_and_head(&harness, &session).await;
    let turn = |harness: &Harness, text: &'static str| {
        let (host, session) = (harness.host.clone(), session.clone());
        async move {
            let client = Client::attach(&host, &session).await;
            host.command(&session, prompt(text))
                .await
                .expect("accepted");
            client
        }
    };
    // A branch from the root, worked on last.
    switch_to(&harness, &session, &root, false).await;
    let mut client = turn(&harness, "second").await;
    next(&mut requests)
        .await
        .answer(finalized_text_message("done"));
    client.pump_until_idle().await;
    let (_, second) = root_and_head(&harness, &session).await;
    assert_ne!(second, first);

    // A switch to the first thread's end with nothing done there is
    // not remembered.
    let writes = harness.persistence.committed_writes();
    switch_to(&harness, &session, &first, false).await;
    assert_eq!(root_and_head(&harness, &session).await.1, first);
    assert_eq!(harness.persistence.committed_writes(), writes);
    drop(client);
    harness.host.shutdown().await;
    let (revived, mut requests) = held_over(&harness);
    assert_eq!(root_and_head(&revived, &session).await.1, second);

    // A prompt after the switch is.
    switch_to(&revived, &session, &first, false).await;
    let mut client = turn(&revived, "third").await;
    let inference = next(&mut requests).await;
    assert_eq!(said(&inference), ["first", "done", "third"]);
    inference.answer(finalized_text_message("done"));
    client.pump_until_idle().await;
    let (_, third) = root_and_head(&revived, &session).await;
    drop(client);
    revived.host.shutdown().await;
    let last = revived.revive(Vec::new());
    assert_eq!(root_and_head(&last, &session).await.1, third);
    assert_eq!(
        stored_prompts(&last, &session),
        ["first", "second", "third"]
    );
    last.host.shutdown().await;
}
