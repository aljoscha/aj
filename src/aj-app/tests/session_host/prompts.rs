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

/// The text of every stored user message of the user thread.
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

    // Refusing the first action leaves no partial thread or pending prompt.
    let (root, tip) = root_and_head(&harness, &session).await;
    let before = harness.stored(&session);
    let threads = harness.persistence.thread_summaries(&session).unwrap();
    harness.persistence.refuse_sqlite_entry_writes(true);
    let refused = fork_prompt(&harness, &session, &root, true, "forked").await;
    harness.persistence.refuse_sqlite_entry_writes(false);
    assert!(refused.is_err(), "a refused first action must fail");
    assert_eq!(harness.stored(&session), before);
    assert_eq!(
        harness.persistence.thread_summaries(&session).unwrap(),
        threads
    );
    assert_eq!(handles.journal.lock().await.head(), Some(&tip));
    assert_eq!(queued_kind(&handles.journal, AgentId::Main), None);
    let fork = fork_prompt(&harness, &session, &root, true, "forked")
        .await
        .unwrap();
    let mut fork_client = Client::attach_branch(&harness.host, &fork).await;
    let inference = next(&mut requests).await;
    assert_eq!(said(&inference), ["forked"]);
    inference.answer(finalized_text_message("done"));
    fork_client.pump_until_idle().await;
    assert_eq!(
        stored_prompts(&harness, &session),
        ["first", "saved", "forked"]
    );
    assert_eq!(handles.journal.lock().await.head(), Some(&tip));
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

/// Accept a fork with its first prompt, optionally changing thinking effort
/// in the same creation transaction.
async fn fork_prompt(
    harness: &Harness,
    session: &str,
    entry: &str,
    change: bool,
    text: &str,
) -> Result<ThreadAddress, HostError> {
    let source = branch_address(&harness.host, session).await;
    let mut changes = ThreadChanges::default();
    if change {
        changes.settings.thinking = Some("off".into());
    }
    harness
        .host
        .fork(
            source.thread,
            ForkRequest {
                at: ForkPoint::Entry(entry.to_owned()),
                changes,
                start: ForkStart::Prompt {
                    input: aj_wire::PromptInput::Text { text: text.into() },
                },
            },
        )
        .await
        .map(|created| {
            assert!(created.incomplete.is_none(), "{created:?}");
            created.address
        })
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

/// Fork acceptance stores the thread with its first input and overrides.
/// A later host resumes that explicit owner without replaying the input.
#[tokio::test]
async fn the_first_prompt_at_a_fork_point_survives_a_crash() {
    let (harness, mut requests, session) = idle_after_a_turn().await;
    let (root, tip) = root_and_head(&harness, &session).await;
    let original = branch_address(&harness.host, &session).await;
    let fork = fork_prompt(&harness, &session, &root, true, "forked")
        .await
        .unwrap();
    let inference = next(&mut requests).await;
    assert_eq!(said(&inference), ["forked"]);
    let created = harness.stored(&session);
    assert_eq!(
        harness
            .persistence
            .thread_summaries(&session)
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        harness
            .host
            .thread_local_handles(original.thread)
            .await
            .unwrap()
            .journal
            .lock()
            .await
            .head(),
        Some(&tip)
    );
    harness.host.shutdown().await;
    let (revived, mut requests) = held_over(&harness);
    let mut client = Client::attach_branch(&revived.host, &fork).await;
    assert!(
        requests.try_recv().is_err(),
        "opening never resumes inference"
    );
    assert_eq!(revived.stored(&session), created);
    revived
        .host
        .thread_command(fork.thread, Command::Continue)
        .await
        .unwrap();
    let resumed = next(&mut requests).await;
    let told = said(&resumed);
    assert_eq!(told[0], "forked");
    assert_eq!(told.len(), 2);
    assert!(
        told[1].contains("The previous turn was interrupted before it finished"),
        "{told:?}"
    );
    resumed.answer(finalized_text_message("continued"));
    client.pump_until_idle().await;
    assert_eq!(stored_prompts(&revived, &session), ["first", "forked"]);
    revived.host.shutdown().await;
}

/// Inspecting history while preparing a client-side fork creates nothing.
#[tokio::test]
async fn inspecting_a_fork_point_creates_no_branch() {
    let (harness, _requests, session) = idle_after_a_turn().await;
    let source = branch_address(&harness.host, &session).await;
    let before = (
        harness.stored(&session),
        harness.persistence.thread_summaries(&session).unwrap(),
        harness.persistence.committed_writes(),
    );
    let _history = harness
        .host
        .thread_history(source.thread, AgentId::Main, u64::MAX, 100)
        .await
        .unwrap();
    let _view = Client::attach_branch(&harness.host, &source).await;
    assert_eq!(
        (
            harness.stored(&session),
            harness.persistence.thread_summaries(&session).unwrap(),
            harness.persistence.committed_writes()
        ),
        before
    );
    harness.host.shutdown().await;
}

/// Branch IDs remain stable across restart. Viewing one writes nothing
/// and a later prompt still reaches the explicitly named owner.
#[tokio::test]
async fn explicit_branch_addresses_survive_reopen_without_persisting_selection() {
    let (harness, mut requests, session) = idle_after_a_turn().await;
    let (root, first) = root_and_head(&harness, &session).await;
    let original = branch_address(&harness.host, &session).await;
    let fork = fork_prompt(&harness, &session, &root, false, "second")
        .await
        .unwrap();
    let mut client = Client::attach_branch(&harness.host, &fork).await;
    next(&mut requests)
        .await
        .answer(finalized_text_message("second done"));
    client.pump_until_idle().await;
    let writes = harness.persistence.committed_writes();
    let original_view = Client::attach_branch(&harness.host, &original).await;
    assert_eq!(
        harness
            .host
            .thread_local_handles(original.thread)
            .await
            .unwrap()
            .journal
            .lock()
            .await
            .head(),
        Some(&first)
    );
    assert_eq!(
        harness.persistence.committed_writes(),
        writes,
        "navigation writes nothing"
    );
    drop((client, original_view));
    harness.host.shutdown().await;
    let (revived, mut requests) = held_over(&harness);
    let mut original_view = Client::attach_branch(&revived.host, &original).await;
    let fork_view = Client::attach_branch(&revived.host, &fork).await;
    assert!(requests.try_recv().is_err());
    assert_eq!(assistant_rows(&original_view.chat, AgentId::Main), ["done"]);
    assert_eq!(
        assistant_rows(&fork_view.chat, AgentId::Main),
        ["second done"]
    );
    branch_prompt(&revived.host, &original, "third").await;
    let request = next(&mut requests).await;
    assert_eq!(said(&request), ["first", "done", "third"]);
    request.answer(finalized_text_message("third done"));
    original_view.pump_until_idle().await;
    assert_eq!(
        stored_prompts(&revived, &session),
        // Cold reads group each Main's work in creation order.
        ["first", "third", "second"]
    );
    revived.host.shutdown().await;
}
