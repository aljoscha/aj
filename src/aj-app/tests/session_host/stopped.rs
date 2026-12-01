//! An agent that waits for the user: its turn was cancelled, or a host
//! that ended cut it short. What is accepted for it is stored and waits,
//! and nothing starts a turn for it until the user does.
//!
//! The claims are about whether a turn starts and what is stored, so they
//! are asserted on the session's row, on the provider's requests and on
//! the rows the store holds beside the entries. Every inference is held
//! open until the test answers it, so a turn that started is still there
//! to be seen.

use super::interruptions::{Inference, command, held, next, resume};
use super::sub_agents::{crashed, said};
use super::tasks::{delivered, delivered_to, eventually, gated};
use super::*;
use tokio::sync::mpsc::UnboundedReceiver;

const TASK_ENDED: &str = "Background task #1 finished:";

/// A call that starts a command in the background which runs until
/// `gate` exists.
fn background(gate: &std::path::Path) -> AssistantMessage {
    calling(
        "backgrounding it",
        "call-task",
        "bash",
        serde_json::json!({
            "command": gated(gate), "run_in_background": true, "description": "background"
        }),
    )
}

/// The rows the store holds for `session` whose line starts with `kind`.
fn rows(harness: &Harness, session: &str, kind: &str) -> Vec<String> {
    let rows = harness.persistence.stored_rows(session).into_iter();
    rows.filter(|row| row.starts_with(kind)).collect()
}

/// Let the recorded command end, wait until `client` is told that the
/// task of `owner` ended, and assert that no turn started for it: the
/// session's row says nothing runs, the provider was asked nothing, and
/// the task notification is stored and waits.
///
/// A wake is started where the task's end is folded, before the command
/// that follows is answered, and its inference stays open. So a turn
/// that started is still running when the row is read.
async fn ends_without_a_turn(
    harness: &Harness,
    session: &str,
    client: &mut Client,
    requests: &mut UnboundedReceiver<Inference>,
    gate: &std::path::Path,
    owner: AgentId,
) {
    assert!(
        rows(harness, session, "pending")
            .iter()
            .all(|row| !row.contains("task_notification")),
        "the command still runs"
    );
    std::fs::write(gate, "").unwrap();
    let ended = frames_until(&mut client.stream, "the task's end", |frame| {
        matches!(frame,
            Frame::Event { event, .. } if matches!(event.known(),
                Some(AgentEvent::TaskEnd { agent_id, .. }) if *agent_id == owner))
    })
    .await;
    for frame in ended {
        client.apply(frame);
    }
    command(
        harness,
        session,
        Command::Goal(aj_agent::goal::GoalAction::Get.into()),
    )
    .await;
    let row = summary(&harness.host, session).await.expect("its row");
    assert!(!row.working, "the task's end started a turn");
    assert!(requests.try_recv().is_err(), "the model was asked");
    let waiting = rows(harness, session, "pending");
    let notifications = waiting.iter().filter(|row| row.contains(TASK_ENDED));
    assert_eq!(notifications.count(), 1, "{waiting:?}");
    assert!(delivered_to(harness, session, owner).await.is_empty());
}

/// A host ends in the middle of a turn that started a background command.
/// The next host finds the turn interrupted and watches the command. When
/// the command ends, no turn starts: the notification is stored and waits
/// with the prompt that was queued behind the turn. `continue` then runs
/// one turn that takes both.
#[tokio::test]
async fn a_task_that_ends_after_a_reopen_does_not_continue_the_interrupted_turn() {
    let scratch = TempDir::new().unwrap();
    let gate = scratch.path().join("gate");
    let (harness, mut requests) = held();
    let session = harness.create().await;
    harness.prompt(&session, "start it and go on").await;
    next(&mut requests).await.answer(background(&gate));
    // The turn's next inference stays open, so the host ends mid-turn.
    let _cut_short = next(&mut requests).await;
    harness.prompt(&session, "queued behind the turn").await;
    assert_eq!(harness.persistence.recorded_tasks(&session).len(), 1);

    let (revived, mut requests, _store) = crashed(harness, &session).await;
    let mut client = Client::attach(&revived.host, &session).await;
    let handles = revived.host.local_handles(&session).await.unwrap();
    assert_eq!(
        handles.journal.turn(AgentId::Main),
        aj_session::TurnState::Interrupted
    );
    assert_eq!(running_tasks(&revived.host, &session).await, 1);

    let main = AgentId::Main;
    ends_without_a_turn(&revived, &session, &mut client, &mut requests, &gate, main).await;
    assert_eq!(
        handles.journal.turn(main),
        aj_session::TurnState::Interrupted,
        "the turn still waits for the user"
    );
    assert_eq!(rows(&revived, &session, "pending").len(), 2);

    command(&revived, &session, Command::Continue).await;
    let inference = next(&mut requests).await;
    let told = said(&inference);
    let count = |needle: &str| told.iter().filter(|text| text.contains(needle)).count();
    assert_eq!(count(TASK_ENDED), 1, "{told:?}");
    assert_eq!(count("queued behind the turn"), 1, "{told:?}");
    inference.answer(finalized_text_message("carrying on"));
    client.pump_until_idle().await;
    assert_eq!(rows(&revived, &session, "pending"), Vec::<String>::new());
    assert_eq!(delivered(&revived, &session).await.len(), 1);
    assert_eq!(handles.journal.turn(main), aj_session::TurnState::Idle);
    drop(handles);
    revived.host.shutdown().await;
}

/// The user cancels a turn while a background command it started runs:
/// while the model answers, or while a tool runs. The agent is stored as
/// stopped. When the command ends, no turn starts and its notification
/// waits. The user's next prompt starts a turn that takes it. The stop is
/// stored, so it holds across a reopen between the cancel and the
/// command's end.
#[tokio::test]
async fn a_task_that_ends_after_a_cancel_waits_for_the_users_next_prompt() {
    for (reopen, cancel_in_tool) in [(false, false), (false, true), (true, false), (true, true)] {
        let scratch = TempDir::new().unwrap();
        let gate = scratch.path().join("gate");
        let (first, mut requests) = held();
        let session = first.create().await;
        let mut client = Client::attach(&first.host, &session).await;
        first.prompt(&session, "start it and go on").await;
        next(&mut requests).await.answer(background(&gate));
        let second = next(&mut requests).await;
        if cancel_in_tool {
            let never = scratch.path().join("never");
            let wait = serde_json::json!({
                "command": gated(&never), "timeout": 300, "description": "wait"
            });
            second.answer(calling("waiting", "call-fg", "bash", wait));
            eventually("the foreground call to be stored", || {
                first.stored(&session).to_string().contains("call-fg")
            })
            .await;
        }
        let cancel = Command::Cancel {
            agent: AgentId::Main,
        };
        command(&first, &session, cancel).await;
        client.pump_until_idle().await;
        let threads = rows(&first, &session, "thread");
        assert_eq!(threads, ["thread 1 main - stopped"], "the cancel is stored");

        // The first host's store outlives it, with the command it runs.
        let (harness, mut requests, _store) = if reopen {
            drop(client);
            let (revived, requests, store) = crashed(first, &session).await;
            client = Client::attach(&revived.host, &session).await;
            (revived, requests, Some(store))
        } else {
            (first, requests, None)
        };
        let handles = harness.host.local_handles(&session).await.unwrap();
        let main = AgentId::Main;
        assert_eq!(handles.journal.turn(main), aj_session::TurnState::Stopped);
        assert_eq!(running_tasks(&harness.host, &session).await, 1);
        ends_without_a_turn(&harness, &session, &mut client, &mut requests, &gate, main).await;
        assert_eq!(handles.journal.turn(main), aj_session::TurnState::Stopped);

        harness.prompt(&session, "what came of it?").await;
        let inference = next(&mut requests).await;
        let told = said(&inference);
        let count = |needle: &str| told.iter().filter(|text| text.contains(needle)).count();
        assert_eq!(count(TASK_ENDED), 1, "{told:?}");
        assert_eq!(told.last().map(String::as_str), Some("what came of it?"));
        inference.answer(finalized_text_message("it finished"));
        client.pump_until_idle().await;
        assert_eq!(rows(&harness, &session, "pending"), Vec::<String>::new());
        assert_eq!(rows(&harness, &session, "thread"), ["thread 1 main - idle"]);
        assert_eq!(delivered(&harness, &session).await.len(), 1);
        drop(handles);
        harness.host.shutdown().await;
    }
}

/// The id of the stored entry of `session` whose record contains `text`.
fn entry_with(harness: &Harness, session: &str, text: &str) -> String {
    let stored = harness.stored(session);
    let records = stored.as_array().expect("records").iter();
    let found = records
        .rev()
        .find(|record| record.to_string().contains(text));
    let id = found.expect("the entry")["id"].as_str();
    id.expect("its id").to_string()
}

/// Which turns wait for `continue` is read for the branch the session is
/// on. An open finds a sub-agent's turn interrupted. On a branch from
/// before the sub-agent was spawned, the first `continue` continues the
/// main agent and names no sub-agent. Back on the first branch the
/// sub-agent's turn still waits, and `continue` resumes it.
#[tokio::test]
async fn continue_resumes_the_interrupted_turns_of_the_branch_it_is_on() {
    let (harness, mut requests) = held();
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    // A cancelled turn, which a branch that ends here can continue.
    harness.prompt(&session, "first thought").await;
    let _cancelled = next(&mut requests).await;
    let cancel = Command::Cancel {
        agent: AgentId::Main,
    };
    command(&harness, &session, cancel).await;
    client.pump_until_idle().await;
    // A sub-agent's run, and a turn the user starts on it afterwards.
    harness.prompt(&session, "delegate it").await;
    let delegate = serde_json::json!({"task": "look into it"});
    let call = calling("delegating", "call-sub", "agent", delegate);
    next(&mut requests).await.answer(call);
    let found = finalized_text_message("the sub found nothing");
    next(&mut requests).await.answer(found);
    let reported = finalized_text_message("nothing to report");
    next(&mut requests).await.answer(reported);
    client.pump_until_idle().await;
    let tip = entry_with(&harness, &session, "nothing to report");
    resume(&harness, &session, 1, "what did you find?").await;
    let _running = next(&mut requests).await;
    drop(client);

    let (revived, mut requests, _store) = crashed(harness, &session).await;
    let handles = revived.host.local_handles(&session).await.unwrap();
    let sub = AgentId::Sub(1);
    assert_eq!(handles.journal.interrupted(), [sub], "what the open found");

    let before_spawn = Command::Head {
        changes: Default::default(),
        target: HeadTarget::Before(entry_with(&revived, &session, "delegate it")),
    };
    command(&revived, &session, before_spawn).await;
    assert_eq!(handles.journal.interrupted(), []);
    let mut client = Client::attach(&revived.host, &session).await;
    command(&revived, &session, Command::Continue).await;
    let inference = next(&mut requests).await;
    let told = said(&inference);
    assert_eq!(told.first().map(String::as_str), Some("first thought"));
    assert!(!told.contains(&"delegate it".to_string()), "{told:?}");
    inference.answer(finalized_text_message("thought through"));
    client.pump_until_idle().await;

    let back = Command::Head {
        changes: Default::default(),
        target: HeadTarget::Entry(tip),
    };
    command(&revived, &session, back).await;
    assert_eq!(handles.journal.interrupted(), [sub]);
    let _client = Client::attach(&revived.host, &session).await;
    command(&revived, &session, Command::Continue).await;
    let inference = next(&mut requests).await;
    let told = said(&inference);
    assert_eq!(told.first().map(String::as_str), Some("look into it"));
    assert!(told.contains(&"what did you find?".to_string()), "{told:?}");
    assert_eq!(handles.journal.interrupted(), []);
    drop(handles);
    revived.host.shutdown().await;
}

/// Leave the branch on which a task notification waits for `owner`, run a
/// turn on another branch and come back.
///
/// The other branch starts before the entry that holds `before`, so it
/// shows neither the task nor a sub-agent spawned after that entry. The
/// notification must stay where it is: the turn there is told nothing of
/// it, the `state` a client is sent there counts none, and the stored row
/// is untouched. Back on the first branch a client is told of it again.
async fn away_and_back(
    harness: &Harness,
    session: &str,
    requests: &mut UnboundedReceiver<Inference>,
    before: &str,
    owner: AgentId,
) {
    let waiting = rows(harness, session, "pending");
    assert_eq!(waiting.len(), 1, "one notification waits: {waiting:?}");
    let tip = {
        let handles = harness.host.local_handles(session).await.unwrap();
        let log = handles.log.lock().await;
        log.head().cloned().expect("a head")
    };
    let head = |target| Command::Head {
        changes: Default::default(),
        target,
    };
    let fork = HeadTarget::Before(entry_with(harness, session, before));
    let switched = harness.host.command(session, head(fork)).await;
    switched.expect("a waiting notification does not hold the branch");

    let mut client = Client::attach(&harness.host, session).await;
    let counted =
        |client: &Client| [AgentId::Main, owner].map(|agent| client.chat.task_notifications(agent));
    assert_eq!(counted(&client), [0, 0], "none waits on this branch");
    harness.prompt(session, "another way").await;
    let inference = next(requests).await;
    let told = said(&inference);
    assert_eq!(told, ["another way"], "the other branch's turn");
    inference.answer(finalized_text_message("gone another way"));
    client.pump_until_idle().await;
    assert_eq!(counted(&client), [0, 0], "none waits on this branch");
    assert!(delivered(harness, session).await.is_empty());
    assert_eq!(rows(harness, session, "pending"), waiting);

    command(harness, session, head(HeadTarget::Entry(tip))).await;
    let client = Client::attach(&harness.host, session).await;
    assert_eq!(client.chat.task_notifications(owner), 1, "it waits here");
}

/// A task notification that waits for a stopped agent does not hold the
/// branch. The user cancels a turn, the background command it started
/// ends, and the session moves to another branch and back. The
/// notification is delivered once, by the user's next prompt on the
/// branch it waits on.
#[tokio::test]
async fn a_waiting_task_notification_stays_on_its_branch_across_a_head_switch() {
    let scratch = TempDir::new().unwrap();
    let gate = scratch.path().join("gate");
    let (harness, mut requests) = held();
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "start it and go on").await;
    next(&mut requests).await.answer(background(&gate));
    let _cancelled = next(&mut requests).await;
    let main = AgentId::Main;
    command(&harness, &session, Command::Cancel { agent: main }).await;
    client.pump_until_idle().await;
    ends_without_a_turn(&harness, &session, &mut client, &mut requests, &gate, main).await;

    away_and_back(
        &harness,
        &session,
        &mut requests,
        "start it and go on",
        main,
    )
    .await;

    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "what came of it?").await;
    let inference = next(&mut requests).await;
    let told = said(&inference);
    let count = |needle: &str| told.iter().filter(|text| text.contains(needle)).count();
    assert_eq!(count(TASK_ENDED), 1, "{told:?}");
    assert_eq!(count("another way"), 0, "{told:?}");
    inference.answer(finalized_text_message("it finished"));
    client.pump_until_idle().await;
    assert_eq!(rows(&harness, &session, "pending"), Vec::<String>::new());
    assert_eq!(delivered(&harness, &session).await.len(), 1);
    assert_eq!(client.chat.task_notifications(main), 0);
    harness.host.shutdown().await;
}

/// The same for a stopped sub-agent's notification, across a switch to a
/// branch that does not show the sub-agent: a message to the sub-agent,
/// back on its branch, delivers it once.
#[tokio::test]
async fn a_stopped_sub_agents_task_notification_stays_on_its_branch_across_a_head_switch() {
    let scratch = TempDir::new().unwrap();
    let gate = scratch.path().join("gate");
    let (harness, mut requests) = held();
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "delegate it").await;
    let delegate = serde_json::json!({"task": "look into it"});
    let call = calling("delegating", "call-sub", "agent", delegate);
    next(&mut requests).await.answer(call);
    let found = finalized_text_message("the sub found nothing");
    next(&mut requests).await.answer(found);
    let reported = finalized_text_message("nothing to report");
    next(&mut requests).await.answer(reported);
    client.pump_until_idle().await;

    let sub = AgentId::Sub(1);
    resume(&harness, &session, 1, "run it").await;
    next(&mut requests).await.answer(background(&gate));
    let _cancelled = next(&mut requests).await;
    command(&harness, &session, Command::Cancel { agent: sub }).await;
    let handles = harness.host.local_handles(&session).await.unwrap();
    eventually("the cancelled turn to be stored as stopped", || {
        handles.journal.turn(sub) == aj_session::TurnState::Stopped
    })
    .await;
    ends_without_a_turn(&harness, &session, &mut client, &mut requests, &gate, sub).await;

    away_and_back(&harness, &session, &mut requests, "delegate it", sub).await;
    assert_eq!(handles.journal.turn(sub), aj_session::TurnState::Stopped);

    resume(&harness, &session, 1, "what came of it?").await;
    let inference = next(&mut requests).await;
    let told = said(&inference);
    let count = |needle: &str| told.iter().filter(|text| text.contains(needle)).count();
    assert_eq!(count(TASK_ENDED), 1, "{told:?}");
    assert_eq!(told.last().map(String::as_str), Some("what came of it?"));
    inference.answer(finalized_text_message("it finished"));
    eventually("the sub-agent's turn to end", || {
        handles.journal.turn(sub) == aj_session::TurnState::Idle
    })
    .await;
    assert_eq!(rows(&harness, &session, "pending"), Vec::<String>::new());
    assert_eq!(delivered_to(&harness, &session, sub).await.len(), 1);
    assert!(delivered(&harness, &session).await.is_empty());
    drop(handles);
    harness.host.shutdown().await;
}

/// A sub-agent whose turn the user cancelled is stopped as the main agent
/// is: the end of a command it started wakes nobody, and a message to the
/// sub-agent runs a turn that takes the notification.
#[tokio::test]
async fn a_stopped_sub_agent_is_not_woken_by_its_task_and_runs_on_a_message() {
    let scratch = TempDir::new().unwrap();
    let gate = scratch.path().join("gate");
    let (harness, mut requests) = held();
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "delegate it").await;
    let delegate = serde_json::json!({"task": "look into it"});
    let call = calling("delegating", "call-sub", "agent", delegate);
    next(&mut requests).await.answer(call);
    let found = finalized_text_message("the sub found nothing");
    next(&mut requests).await.answer(found);
    let reported = finalized_text_message("nothing to report");
    next(&mut requests).await.answer(reported);
    client.pump_until_idle().await;

    // A turn the user starts on the sub-agent and cancels.
    let sub = AgentId::Sub(1);
    resume(&harness, &session, 1, "run it").await;
    next(&mut requests).await.answer(background(&gate));
    let _cancelled = next(&mut requests).await;
    command(&harness, &session, Command::Cancel { agent: sub }).await;
    let handles = harness.host.local_handles(&session).await.unwrap();
    eventually("the cancelled turn to be stored as stopped", || {
        handles.journal.turn(sub) == aj_session::TurnState::Stopped
    })
    .await;
    let threads = rows(&harness, &session, "thread");
    assert_eq!(threads[1], "thread 2 sub 1 stopped", "{threads:?}");

    ends_without_a_turn(&harness, &session, &mut client, &mut requests, &gate, sub).await;
    assert_eq!(handles.journal.turn(sub), aj_session::TurnState::Stopped);

    resume(&harness, &session, 1, "what came of it?").await;
    let inference = next(&mut requests).await;
    let told = said(&inference);
    let count = |needle: &str| told.iter().filter(|text| text.contains(needle)).count();
    assert_eq!(count(TASK_ENDED), 1, "{told:?}");
    assert_eq!(told.last().map(String::as_str), Some("what came of it?"));
    inference.answer(finalized_text_message("it finished"));
    eventually("the sub-agent's turn to end", || {
        handles.journal.turn(sub) == aj_session::TurnState::Idle
    })
    .await;
    assert_eq!(rows(&harness, &session, "pending"), Vec::<String>::new());
    assert_eq!(delivered_to(&harness, &session, sub).await.len(), 1);
    assert!(delivered(&harness, &session).await.is_empty());
    drop(handles);
    harness.host.shutdown().await;
}
