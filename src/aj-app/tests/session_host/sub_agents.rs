//! Sub-agents across hosts and head switches: a sub-agent is its stored
//! thread, and a host that holds no live agent for it builds one from
//! that. `host.shutdown()` stands in for a process ending.
//!
//! The claims are about what the model is sent and what is stored, so they
//! are asserted on the provider's request and the stored entries.

use super::interruptions::{Inference, command, held, held_over, next, resume};
use super::tasks::eventually;
use super::*;
use aj_models::types::{Message, UserContent as Content};

/// The text of every user and assistant message of a request, in order.
pub(super) fn said(inference: &Inference) -> Vec<String> {
    let text = |message: &Message| match message {
        Message::User(user) => Some(
            user.content
                .iter()
                .filter_map(|block| match block {
                    Content::Text(text) => Some(text.text.as_str()),
                    Content::Image(_) => None,
                })
                .collect::<String>(),
        ),
        Message::Assistant(assistant) => Some(
            assistant
                .content
                .iter()
                .filter_map(|block| match block {
                    AssistantContent::Text(text) => Some(text.text.as_str()),
                    _ => None,
                })
                .collect::<String>(),
        ),
        Message::ToolResult(_) => None,
    };
    inference.context.messages.iter().filter_map(text).collect()
}

/// How many stored entries of `session` have the entry type `kind`.
fn stored_count(harness: &Harness, session: &str, kind: &str) -> usize {
    let stored = harness.stored(session);
    let records = stored.as_array().expect("records");
    records
        .iter()
        .filter(|record| record["type"] == kind)
        .count()
}

/// The main transcript a fresh attach shows.
async fn main_transcript(harness: &Harness, session: &str) -> serde_json::Value {
    let client = Client::attach(&harness.host, session).await;
    let state = client.canonical();
    serde_json::to_value(&state.agent(AgentId::Main).expect("main transcript").entries)
        .expect("entries serialize")
}

/// Wait for sub-agent `child`'s turn to end and for the host to have
/// stored that it did.
async fn sub_idle(harness: &Harness, client: &mut Client, child: usize) {
    let frames = frames_until(&mut client.stream, "the sub-agent's turn to end", |frame| {
        matches!(frame,
            Frame::Event { event, .. } if matches!(event.known(),
                Some(AgentEvent::AgentEnd { agent_id, .. }) if *agent_id == AgentId::Sub(child))
        )
    })
    .await;
    for frame in frames {
        let _ = client.client.apply(&mut client.chat, frame);
    }
    let session = client.client.session().to_string();
    bounded("the sub-agent's turn to be reaped", async {
        loop {
            let list = harness.host.sessions().await.expect("sessions");
            let row = list.sessions.iter().find(|entry| entry.id == session);
            if row.is_some_and(|entry| !entry.working) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
}

/// The bodies of the task notifications in the main agent's stored transcript.
async fn main_notices(harness: &Harness, session: &str) -> Vec<String> {
    let client = Client::attach(&harness.host, session).await;
    let state = client.canonical();
    let entries = &state.agent(AgentId::Main).expect("main transcript").entries;
    let notices = entries.iter().filter_map(|entry| match entry {
        aj_app::test_support::CanonicalEntry::TaskNotification { body, .. } => Some(body.clone()),
        _ => None,
    });
    notices.collect()
}

/// A session whose first turn ran a blocking sub-agent to its end, followed
/// by one more turn.
async fn delegated() -> (Harness, String) {
    let mut script = sub_agent_turn();
    script.push(finalized_text_message("and that was that"));
    let harness = Harness::new(script);
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "delegate it").await;
    client.pump_until_idle().await;
    harness.prompt(&session, "anything else?").await;
    client.pump_until_idle().await;
    (harness, session)
}

/// Append a compaction and enough records after it that a reopen's window
/// starts after everything the log holds now.
fn later_compacted(log: &mut aj_session::SessionLog) {
    let later = aj_session::LogEntryKind::Message {
        message: aj_agent::message::AgentMessage::wire(Message::User(
            aj_models::types::UserMessage::text("much later"),
        )),
    };
    let kept = log.append(aj_agent::events::AgentId::Main, later);
    let kept = kept.expect("append a message").id;
    let usage = Default::default();
    log.append_compaction(
        aj_agent::events::AgentId::Main,
        "SUMMARY".into(),
        kept,
        vec![],
        1,
        None,
        None,
        usage,
    )
    .expect("append a compaction");
    for index in 0..=aj_session::DISPLAY_TAIL {
        let level = if index % 2 == 0 { "low" } else { "off" };
        log.append(
            aj_agent::events::AgentId::Main,
            aj_session::LogEntryKind::ThinkingChange {
                level: level.to_string(),
            },
        )
        .expect("append a settings record");
    }
}

/// A sub-agent that finished under one host is prompted under the next. It
/// answers from its own thread, read from the store even when the
/// reopen holds none of it, under its own cache key and the session's
/// prompt. Its box stays closed: the continuation writes no second spawn or
/// end and tells the parent nothing.
#[tokio::test]
async fn a_finished_sub_agent_is_prompted_after_a_reopen() {
    let (harness, session) = delegated().await;
    {
        let handles = harness.host.local_handles(&session).await.unwrap();
        later_compacted(&mut *handles.log.lock().await);
    }
    harness.host.shutdown().await;

    let (revived, mut requests) = held_over(&harness);
    let handles = revived.host.local_handles(&session).await.unwrap();
    assert!(handles.registry.ids().is_empty(), "nothing is built yet");
    let system_prompt = {
        let log = handles.log.lock().await;
        log.latest_leaf(aj_agent::events::AgentId::Sub(1))
            .expect("the run");
        log.system_prompt().unwrap().expect("a system prompt")
    };
    let before = main_transcript(&revived, &session).await;

    let mut client = Client::attach(&revived.host, &session).await;
    resume(&revived, &session, 1, "what did you find?").await;
    let inference = next(&mut requests).await;
    assert_eq!(
        said(&inference),
        [
            "look into it",
            "the sub found nothing",
            "what did you find?"
        ],
        "the request continues the sub-agent's own thread"
    );
    assert_eq!(
        inference.context.system_prompt.as_deref(),
        Some(system_prompt.as_str())
    );
    assert_eq!(inference.cache_key, Some(format!("{session}:sub:1")));
    let tools: Vec<_> = inference
        .context
        .tools
        .iter()
        .map(|tool| &tool.name)
        .collect();
    assert!(
        tools.iter().any(|name| *name == "bash") && !tools.iter().any(|name| *name == "agent"),
        "a sub-agent's tools: {tools:?}"
    );
    inference.answer(finalized_text_message("nothing, as I said"));
    sub_idle(&revived, &mut client, 1).await;
    assert_eq!(handles.registry.ids(), [1]);

    assert_eq!(stored_count(&harness, &session, "sub_agent_spawn"), 1);
    assert_eq!(stored_count(&harness, &session, "sub_agent_end"), 1);
    assert_eq!(main_transcript(&revived, &session).await, before);
    // The next prompt goes to the agent that was built.
    resume(&revived, &session, 1, "sure?").await;
    let inference = next(&mut requests).await;
    assert_eq!(said(&inference).len(), 5, "{:?}", said(&inference));
    inference.answer(finalized_text_message("sure"));
    sub_idle(&revived, &mut client, 1).await;
    revived.host.shutdown().await;
}

/// A client attaches when a finished sub-agent's run lies before the
/// display tail, so its block holds nothing of the run. The sub-agent is
/// then sent a message. The client cannot place the run's new entries and
/// asks for a block that starts afresh. That block carries the run's spawn
/// and end, because the run now reaches into the tail, so the client
/// shows what a client that attaches now shows: no box opened or changed.
/// The run's next entries are placed, and the client does not ask again.
#[tokio::test]
async fn a_client_given_nothing_of_a_run_starts_afresh_when_the_run_goes_on() {
    let (harness, session) = delegated().await;
    {
        let handles = harness.host.local_handles(&session).await.unwrap();
        later_compacted(&mut *handles.log.lock().await);
    }
    harness.host.shutdown().await;
    let (revived, mut requests) = held_over(&harness);
    let sub = AgentId::Sub(1);
    let boxes = |state: &CanonicalState| {
        let main = &state.agent(AgentId::Main).expect("main transcript").entries;
        let boxes = main
            .iter()
            .filter(|entry| matches!(entry, aj_app::test_support::CanonicalEntry::SubAgent { .. }));
        boxes.count()
    };
    /// The kinds of the entries of sub-agent 1 that `frames` carry.
    fn of_run(frames: &[Frame]) -> Vec<&'static str> {
        let mut kinds = Vec::new();
        for frame in frames {
            let Frame::Entries { entries, .. } = frame else {
                continue;
            };
            let entries = entries.clone().read().expect("readable entries");
            for placed in entries.entries {
                if placed.entry.agent_id != Some(1) {
                    continue;
                }
                kinds.push(match placed.entry.entry {
                    aj_session::LogEntryKind::SubAgentSpawn { .. } => "spawn",
                    aj_session::LogEntryKind::SubAgentEnd { .. } => "end",
                    aj_session::LogEntryKind::Message { .. } => "message",
                    _ => "other",
                });
            }
        }
        kinds
    }

    let mut client = Client::attach(&revived.host, &session).await;
    assert_eq!(of_run(&client.applied), [""; 0], "the block holds no run");
    assert_eq!(boxes(&client.canonical()), 0);

    resume(&revived, &session, 1, "what did you find?").await;
    let inference = next(&mut requests).await;
    inference.answer(finalized_text_message("nothing, as I said"));
    sub_idle(&revived, &mut client, 1).await;
    assert!(client.client.needs_reattach(), "the run cannot be placed");
    assert_eq!(client.client.cursor(), None, "a fresh block is asked for");

    // The frontend's re-attach, with the cursor the client offers.
    let again = async |client: &mut Client| {
        client.client.attach_requested();
        let request = AttachRequest {
            session: session.clone(),
            cursor: client.client.cursor(),
        };
        client.stream = revived.host.attach(&[request]).await.expect("attach");
        client.apply_block().await
    };
    let block = again(&mut client).await;
    assert_eq!(
        of_run(&block),
        ["spawn", "message", "end", "message", "message"],
        "the run's start, its last response, its end and what followed"
    );
    assert!(!client.client.needs_reattach(), "the fresh block is placed");
    let fresh = Client::attach(&revived.host, &session).await;
    let what = "started afresh and attached now";
    assert_canonical_eq(&client.canonical(), &fresh.canonical(), what);
    assert_eq!(boxes(&client.canonical()), 0, "no box was opened");
    let child = client.canonical();
    let child = serde_json::to_string(&child.agent(sub).expect("its transcript").entries);
    assert!(child.unwrap().contains("what did you find?"));

    // The run goes on. The client knows it now.
    resume(&revived, &session, 1, "sure?").await;
    next(&mut requests)
        .await
        .answer(finalized_text_message("sure"));
    sub_idle(&revived, &mut client, 1).await;
    assert!(!client.client.needs_reattach(), "nothing asks again");
    let fresh = Client::attach(&revived.host, &session).await;
    assert_canonical_eq(&client.canonical(), &fresh.canonical(), what);
    assert_eq!(boxes(&client.canonical()), 0, "no box was opened");
    revived.host.shutdown().await;
}

/// A head switch drops the live sub-agents. One the new branch does not
/// show is refused. Back on a branch that shows it, it is built from its
/// stored run and answers with its earlier context.
#[tokio::test]
async fn a_sub_agent_is_prompted_after_a_head_switch_away_and_back() {
    let (harness, session) = delegated().await;
    harness.host.shutdown().await;
    let (revived, mut requests) = held_over(&harness);
    let mut client = Client::attach(&revived.host, &session).await;
    // The agent is live before the switch, so the switch has one to drop.
    resume(&revived, &session, 1, "what did you find?").await;
    next(&mut requests)
        .await
        .answer(finalized_text_message("nothing, as I said"));
    sub_idle(&revived, &mut client, 1).await;
    let handles = revived.host.local_handles(&session).await.unwrap();
    assert_eq!(handles.registry.ids(), [1]);

    let (root, tip) = {
        let log = handles.log.lock().await;
        let root = log.system_prompt_id().cloned().expect("a root");
        (root, log.head().cloned().expect("a head"))
    };
    let head = |entry: &String| Command::Head {
        changes: Default::default(),
        target: HeadTarget::Entry(entry.clone()),
    };
    command(&revived, &session, head(&root)).await;
    assert!(handles.registry.ids().is_empty());
    let prompt = Command::Prompt {
        agent: AgentId::Sub(1),
        content: vec![UserContent::text("still there?")],
    };
    let refused = revived.host.command(&session, prompt).await;
    assert!(
        matches!(&refused, Err(HostError::Conflict { reason }) if reason.contains("no run on this branch")),
        "{refused:?}"
    );

    command(&revived, &session, head(&tip)).await;
    assert!(
        handles.registry.ids().is_empty(),
        "built on use, not on the switch"
    );
    let mut client = Client::attach(&revived.host, &session).await;
    resume(&revived, &session, 1, "still there?").await;
    let inference = next(&mut requests).await;
    assert_eq!(
        said(&inference),
        [
            "look into it",
            "the sub found nothing",
            "what did you find?",
            "nothing, as I said",
            "still there?"
        ]
    );
    inference.answer(finalized_text_message("yes"));
    sub_idle(&revived, &mut client, 1).await;
    assert_eq!(stored_count(&harness, &session, "sub_agent_end"), 1);
    revived.host.shutdown().await;
}

/// A settings change for a sub-agent of an earlier host is applied: the
/// sub-agent is built to take it.
#[tokio::test]
async fn a_setting_is_changed_for_a_sub_agent_of_an_earlier_host() {
    let (harness, session) = delegated().await;
    harness.host.shutdown().await;
    let revived = harness.revive(Vec::new());
    let change = Command::Settings(SettingsChange {
        agent: AgentId::Sub(1),
        persist: PersistAction::None,
        axis: SettingsAxis::Thinking(Some(aj_models::ThinkingConfig::High)),
    });
    command(&revived, &session, change).await;
    let handles = revived.host.local_handles(&session).await.unwrap();
    assert_eq!(handles.registry.ids(), [1]);
    revived.host.shutdown().await;
}

/// A message queued for a busy sub-agent is saved under the sub-agent's
/// thread. The next host puts it back without starting a turn, and
/// the sub-agent's next turn delivers it once.
#[tokio::test]
async fn a_sub_agents_queued_message_survives_a_reopen() {
    let (harness, mut requests) = held();
    let session = harness.create().await;
    let _client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "delegate it").await;
    next(&mut requests).await.answer(calling(
        "delegating",
        "call-sub",
        "agent",
        serde_json::json!({"task": "look into it"}),
    ));
    // The sub-agent's first inference stays open, so it is busy.
    let _running = next(&mut requests).await;
    resume(&harness, &session, 1, "also check the logs").await;
    let queued = |handles: &aj_app::host::LocalHandles| {
        aj_app::test_support::queued_text(&handles.journal, AgentId::Sub(1))
    };
    let handles = harness.host.local_handles(&session).await.unwrap();
    assert_eq!(queued(&handles), "also check the logs");
    drop(handles);
    harness.host.shutdown().await;

    let (revived, mut requests) = held_over(&harness);
    let handles = revived.host.local_handles(&session).await.unwrap();
    assert_eq!(queued(&handles), "also check the logs");
    assert_eq!(handles.registry.ids(), [1], "built to receive it");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(requests.try_recv().is_err(), "the reopen starts no turn");

    let mut client = Client::attach(&revived.host, &session).await;
    resume(&revived, &session, 1, "go on").await;
    let inference = next(&mut requests).await;
    let said = said(&inference);
    // The prompt that starts the turn joins the restored message.
    let delivered = said
        .iter()
        .filter(|text| text.contains("also check the logs"));
    assert_eq!(delivered.count(), 1, "{said:?}");
    assert_eq!(
        said.last().map(String::as_str),
        Some("also check the logs\ngo on")
    );
    assert_eq!(said.first().map(String::as_str), Some("look into it"));
    inference.answer(finalized_text_message("checked"));
    sub_idle(&revived, &mut client, 1).await;
    assert_eq!(queued(&handles), "");
    drop(handles);
    revived.host.shutdown().await;

    let third = revived.revive(Vec::new());
    let handles = third.host.local_handles(&session).await.unwrap();
    assert_eq!(queued(&handles), "", "delivered once");
    drop(handles);
    third.host.shutdown().await;
}

/// End `harness`'s host as its process dying would: its drivers are aborted
/// where they stand and nothing is written afterwards. Returns a host over
/// the same store whose inferences the test answers, and what keeps the
/// store alive. That drops the task guard before the directory, as the
/// harness does, so the guard still finds the store.
pub(super) async fn crashed(
    harness: Harness,
    session: &str,
) -> (
    Harness,
    tokio::sync::mpsc::UnboundedReceiver<Inference>,
    impl Sized,
) {
    let (revived, requests) = held_over(&harness);
    let Harness {
        host,
        persistence,
        _dir,
        _tasks,
        ..
    } = harness;
    drop(host);
    bounded("the dead host to let go of the session", async {
        loop {
            let lock = SessionLock::try_acquire(&persistence, session, "a-later-host");
            if lock.expect("try_acquire").is_some() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    (revived, requests, (_tasks, _dir))
}

/// The report on sub-agent `child`'s box in a fresh attach, with its status.
async fn concluded(harness: &Harness, session: &str, child: usize) -> (String, String) {
    let client = Client::attach(&harness.host, session).await;
    let state = client.canonical();
    let main = &state.agent(AgentId::Main).expect("main transcript").entries;
    let found = main.iter().find_map(|entry| match entry {
        aj_app::test_support::CanonicalEntry::SubAgent {
            child: n,
            status,
            report,
            ..
        } if *n == child => Some((format!("{status:?}"), report.clone().unwrap_or_default())),
        _ => None,
    });
    found.expect("the sub-agent's box")
}

/// A failed ID allocation leaves no child run or live task for recovery to settle.
#[tokio::test]
async fn refused_task_allocation_starts_no_background_agent() {
    let harness = Harness::new(vec![
        calling(
            "delegate",
            "call-bg",
            "agent",
            serde_json::json!({
                "task": "must not run", "run_in_background": true,
            }),
        ),
        finalized_text_message("allocation refused"),
    ]);
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.persistence.refuse_sqlite_task_allocations(true);
    harness.prompt(&session, "delegate").await;
    client.pump_until_idle().await;
    let entries = super::delegation_cancel::entries(&harness, &session);
    let (at, result) = super::delegation_cancel::result_of(&entries, "call-bg");
    assert!(
        result.contains("injected task allocation failure"),
        "{result}"
    );
    assert!(
        matches!(&entries[at].entry, aj_session::LogEntryKind::Message { message }
        if matches!(message.as_stored_wire(), Some(Message::ToolResult(result)) if result.is_error))
    );
    let handles = harness.host.local_handles(&session).await.unwrap();
    assert!(handles.task_registry.snapshot().is_empty());
    assert!(handles.registry.ids().is_empty());
    assert!(handles.journal.working_subs().is_empty());
    assert_eq!(stored_count(&harness, &session, "sub_agent_spawn"), 0);
    assert_eq!(handles.log.lock().await.last_task_id().unwrap(), 0);
    harness.host.shutdown().await;
}

/// A session whose main turn started a background sub-agent and ended. The
/// sub-agent's first inference, returned, is still open.
async fn background_run() -> (Harness, String, Inference) {
    let (harness, mut requests) = held();
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "kick it off").await;
    next(&mut requests).await.answer(calling(
        "kicking that off",
        "call-bg",
        "agent",
        serde_json::json!({"task": "look into it", "run_in_background": true}),
    ));
    // The parent's next inference and the sub-agent's first, in either
    // order. The parent's turn ends and the sub-agent's stays open.
    let (first, second) = (next(&mut requests).await, next(&mut requests).await);
    let parents = |inference: &Inference| said(inference).contains(&"kick it off".to_string());
    let (parent, running) = if parents(&first) {
        (first, second)
    } else {
        (second, first)
    };
    parent.answer(finalized_text_message("it is running"));
    client.pump_until_idle().await;
    assert_eq!(stored_count(&harness, &session, "sub_agent_end"), 0);
    (harness, session, running)
}

/// The sub-agents the store says an earlier process left work for, read
/// while no host holds the session.
fn left(harness: &Harness, session: &str) -> Vec<aj_session::LeftSubAgent> {
    let log = aj_session::SessionLog::resume(&harness.persistence, session);
    let left = log.expect("read the session").sub_agents_with_work();
    left.expect("read what was left")
}

/// Interrupted background assignments survive repeated opens and report only
/// after Continue finishes the child. Recovery also finalizes a saved response
/// whose atomic completion write failed, without asking the model again.
#[tokio::test]
async fn a_background_run_resumes_or_delivers_its_saved_response_once() {
    for completion_refused in [false, true] {
        let (harness, session, running) = background_run().await;
        let persistence = harness.persistence.clone();
        if completion_refused {
            let handles = harness.host.local_handles(&session).await.unwrap();
            persistence.refuse_sqlite_pending_writes();
            running.answer(finalized_text_message("finished checklist"));
            eventually("the completion write to fail", || {
                handles.journal.is_closed()
            })
            .await;
            assert!(
                harness
                    .stored(&session)
                    .to_string()
                    .contains("finished checklist")
            );
            assert_eq!(stored_count(&harness, &session, "sub_agent_end"), 0);
            assert_eq!(waiting_notices(&handles.journal, AgentId::Main), 0);
            persistence.allow_sqlite_pending_writes();
        }
        let (revived, mut requests, _store) = crashed(harness, &session).await;
        if completion_refused {
            persistence.refuse_sqlite_entry_writes(true);
            assert!(revived.host.local_handles(&session).await.is_err());
            persistence.refuse_sqlite_entry_writes(false);
            assert_eq!(stored_count(&revived, &session, "sub_agent_end"), 0);
            assert!(
                !persistence
                    .stored_rows(&session)
                    .iter()
                    .any(|row| row.starts_with("pending"))
            );
        }
        let _client = Client::attach(&revived.host, &session).await;
        assert_eq!(
            stored_count(&revived, &session, "sub_agent_end"),
            usize::from(completion_refused)
        );
        assert!(main_notices(&revived, &session).await.is_empty());
        assert!(requests.try_recv().is_err(), "reopen starts no inference");
        revived.host.shutdown().await;

        let (again, mut requests) = held_over(&revived);
        let mut client = Client::attach(&again.host, &session).await;
        assert!(
            requests.try_recv().is_err(),
            "repeat reopen starts no inference"
        );
        command(&again, &session, Command::Continue).await;
        if !completion_refused {
            let child = next(&mut requests).await;
            assert_eq!(child.cache_key, Some(format!("{session}:sub:1")));
            assert!(said(&child).contains(&"look into it".to_owned()));
            assert!(
                requests.try_recv().is_err(),
                "no parent turn before a background report"
            );
            child.answer(finalized_text_message("finished checklist"));
        }
        let parent = next(&mut requests).await;
        assert_ne!(parent.cache_key, Some(format!("{session}:sub:1")));
        assert_eq!(stored_count(&again, &session, "sub_agent_end"), 1);
        assert_eq!(
            said(&parent)
                .iter()
                .filter(|text| text.contains("finished checklist"))
                .count(),
            1
        );
        parent.answer(finalized_text_message("noted"));
        client.pump_until_idle().await;
        assert_eq!(main_notices(&again, &session).await.len(), 1);
        again.host.shutdown().await;

        let (third, mut requests) = held_over(&again);
        let _client = Client::attach(&third.host, &session).await;
        assert_eq!(stored_count(&third, &session, "sub_agent_spawn"), 1);
        assert_eq!(stored_count(&third, &session, "sub_agent_end"), 1);
        assert_eq!(main_notices(&third, &session).await.len(), 1);
        assert_eq!(notices_waiting(&third, &session, AgentId::Main).await, 0);
        assert!(
            third
                .host
                .command(&session, Command::Continue)
                .await
                .is_err()
        );
        assert!(requests.try_recv().is_err(), "no duplicate execution");
        third.host.shutdown().await;
    }
}

/// A background run that finishes just before its host dies has told its
/// parent once: the task notification and end record share a commit, so
/// the next host finds the report among the parent's pending work and
/// neither loses it nor adds an "interrupted" notice to it.
#[tokio::test]
async fn a_background_run_that_ended_as_its_host_died_tells_its_parent_once() {
    let (harness, session, running) = background_run().await;
    let announced = |harness: &Harness| {
        let rows = harness.persistence.stored_rows(&session);
        let queued = rows.into_iter().filter(|row| row.starts_with("pending"));
        queued.collect::<Vec<_>>()
    };
    let waiting = announced(&harness);
    assert!(
        waiting.is_empty(),
        "a running run saves nothing: {waiting:?}"
    );

    // The parent cannot take the notice: its wake waits for the agent. So
    // the host dies with the run ended and the notice undelivered.
    let handles = harness.host.local_handles(&session).await.unwrap();
    let parent = Arc::clone(&handles.agent).lock_owned().await;
    running.answer(finalized_text_message("the report"));
    eventually("the run's end to be stored", || {
        stored_count(&harness, &session, "sub_agent_end") == 1
    })
    .await;
    let waiting = announced(&harness);
    assert_eq!(waiting.len(), 1, "one notice under one id: {waiting:?}");
    assert!(waiting[0].contains("the report"), "{waiting:?}");
    let (revived, mut requests, _store) = crashed(harness, &session).await;
    drop((parent, handles));

    assert_eq!(notices_waiting(&revived, &session, AgentId::Main).await, 1);
    assert_eq!(stored_count(&revived, &session, "sub_agent_end"), 1);
    let mut client = Client::attach(&revived.host, &session).await;
    command(&revived, &session, Command::Continue).await;
    let inference = next(&mut requests).await;
    let told: Vec<_> = said(&inference)
        .into_iter()
        .filter(|text| text.contains("agent 1"))
        .collect();
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0].contains("the report"), "{told:?}");
    assert!(!told[0].contains("interrupted"), "{told:?}");
    inference.answer(finalized_text_message("noted"));
    client.pump_until_idle().await;
    revived.host.shutdown().await;

    let third = revived.revive(Vec::new());
    assert_eq!(
        notices_waiting(&third, &session, AgentId::Main).await,
        0,
        "delivered once"
    );
    assert_eq!(main_notices(&third, &session).await.len(), 1);
    assert_eq!(stored_count(&third, &session, "sub_agent_end"), 1);
    third.host.shutdown().await;
}

/// An older host could save a run's notification without its end record.
/// It left the report, not the announcement. The next open
/// closes the run without a second notice and keeps the report.
#[tokio::test]
async fn a_run_whose_completion_was_saved_without_its_end_keeps_the_report() {
    let (harness, session, _running) = background_run().await;
    let (revived, _requests, _store) = crashed(harness, &session).await;
    {
        // The intermediate state an older writer could leave.
        let log = aj_session::SessionLog::resume(&revived.persistence, &session).unwrap();
        let mut report = aj_agent::message::AgentMessage::task_notification(
            aj_agent::message::TaskNotification::new(
                "agent 1".into(),
                aj_agent::message::TaskNotificationKind::Agent,
                aj_agent::message::TaskOutcome::Succeeded,
                "Background task #1 finished: agent 1 — the report".into(),
            ),
        );
        report.set_id(aj_agent::interrupted_run_notice(1).id().to_owned());
        let saved = log.save_task_notification(AgentId::Main, &report);
        saved.expect("save the completion");
    }

    assert_eq!(notices_waiting(&revived, &session, AgentId::Main).await, 1);
    assert_eq!(stored_count(&revived, &session, "sub_agent_end"), 1);
    let (_, report) = concluded(&revived, &session, 1).await;
    assert!(report.contains("sub-agent finished"), "{report}");
    let rows = revived.persistence.stored_rows(&session);
    let queued: Vec<_> = rows
        .iter()
        .filter(|row| row.starts_with("pending"))
        .collect();
    assert_eq!(queued.len(), 1, "{rows:?}");
    assert!(queued[0].contains("the report"), "{rows:?}");
    revived.host.shutdown().await;
}

/// A lost direct call gets a non-error placeholder, not a report. Continue
/// runs the child first and the parent's provider sees its durable report once.
#[tokio::test]
async fn a_foreground_assignment_survives_restart_and_reports_before_parent_inference() {
    for stopped in [false, true] {
        let (harness, mut requests) = held();
        let session = harness.create().await;
        harness.prompt(&session, "delegate it").await;
        next(&mut requests).await.answer(calling(
            "delegating",
            "call-sub",
            "agent",
            serde_json::json!({"task": "look into it"}),
        ));
        let _running = next(&mut requests).await;
        if stopped {
            command(
                &harness,
                &session,
                Command::Cancel {
                    agent: AgentId::Sub(1),
                },
            )
            .await;
            let handles = harness.host.local_handles(&session).await.unwrap();
            eventually("child stopped", || {
                handles.journal.turn(AgentId::Sub(1)) == aj_session::TurnState::Stopped
            })
            .await;
        }
        // Shutdown has the same recovery contract as a dead process.
        harness.host.shutdown().await;
        let (revived, mut requests) = held_over(&harness);
        let handles = revived.host.local_handles(&session).await.unwrap();
        let entries = super::delegation_cancel::entries(&revived, &session);
        let (at, placeholder) = super::delegation_cancel::result_of(&entries, "call-sub");
        for needle in [
            "assignment remains outstanding",
            "report",
            "notification",
            "Do not delegate",
        ] {
            assert!(placeholder.contains(needle), "{placeholder}");
        }
        assert!(
            matches!(&entries[at].entry, aj_session::LogEntryKind::Message { message }
            if matches!(message.as_stored_wire(), Some(Message::ToolResult(result)) if !result.is_error))
        );
        assert_eq!(stored_count(&revived, &session, "sub_agent_end"), 0);
        assert_eq!(
            concluded(&revived, &session, 1).await,
            ("Running".to_owned(), String::new())
        );
        assert!(main_notices(&revived, &session).await.is_empty());
        assert!(requests.try_recv().is_err(), "open starts no inference");
        drop(handles);
        revived.host.shutdown().await;

        let (again, mut requests) = held_over(&revived);
        let mut client = Client::attach(&again.host, &session).await;
        command(&again, &session, Command::Continue).await;
        if stopped {
            // Continue must neither resume an explicitly stopped child nor
            // let the parent replace its outstanding assignment.
            assert!(
                requests.try_recv().is_err(),
                "stopped assignment stays assigned"
            );
            assert_eq!(stored_count(&again, &session, "sub_agent_end"), 0);
            resume(&again, &session, 1, "carry on").await;
        }
        let child = next(&mut requests).await;
        assert_eq!(child.cache_key, Some(format!("{session}:sub:1")));
        assert!(said(&child).contains(&"look into it".to_owned()));
        if stopped {
            assert!(
                said(&child).iter().any(|text| text.contains("carry on")),
                "only the explicit prompt resumes a stopped child"
            );
        }
        assert!(
            requests.try_recv().is_err(),
            "parent cannot infer before report"
        );
        child.answer(finalized_text_message("found the evidence"));
        let parent = next(&mut requests).await;
        assert_ne!(parent.cache_key, Some(format!("{session}:sub:1")));
        assert_eq!(stored_count(&again, &session, "sub_agent_end"), 1);
        assert_eq!(
            said(&parent)
                .iter()
                .filter(|text| text.contains("found the evidence"))
                .count(),
            1
        );
        let notices = main_notices(&again, &session).await;
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(notices[0].contains("found the evidence"));
        parent.answer(finalized_text_message("done"));
        client.pump_until_idle().await;
        again.host.shutdown().await;

        let (third, mut requests) = held_over(&again);
        let _client = Client::attach(&third.host, &session).await;
        assert_eq!(stored_count(&third, &session, "sub_agent_spawn"), 1);
        assert_eq!(stored_count(&third, &session, "sub_agent_end"), 1);
        assert_eq!(main_notices(&third, &session).await.len(), 1);
        assert_eq!(notices_waiting(&third, &session, AgentId::Main).await, 0);
        assert!(
            third
                .host
                .command(&session, Command::Continue)
                .await
                .is_err()
        );
        assert!(requests.try_recv().is_err(), "no duplicate execution");
        third.host.shutdown().await;
    }
}

/// A recovered direct call has no live tool waiter. Its report still shares
/// the end transaction, and a failed commit cannot release parent inference.
#[tokio::test]
async fn a_restored_direct_report_must_commit_before_the_parent_can_infer() {
    let (harness, mut requests) = held();
    let session = harness.create().await;
    harness.prompt(&session, "delegate it").await;
    next(&mut requests).await.answer(calling(
        "delegating",
        "call-sub",
        "agent",
        serde_json::json!({"task": "look into it"}),
    ));
    let _running = next(&mut requests).await;
    let (revived, mut requests, _store) = crashed(harness, &session).await;
    let handles = revived.host.local_handles(&session).await.unwrap();
    command(&revived, &session, Command::Continue).await;
    let child = next(&mut requests).await;
    assert_eq!(child.cache_key, Some(format!("{session}:sub:1")));
    revived.persistence.refuse_sqlite_pending_writes();
    child.answer(finalized_text_message("durable direct evidence"));
    eventually("the report transaction to fail", || {
        handles.journal.is_closed()
    })
    .await;
    assert!(
        revived
            .stored(&session)
            .to_string()
            .contains("durable direct evidence")
    );
    assert_eq!(stored_count(&revived, &session, "sub_agent_end"), 0);
    assert!(
        !revived
            .persistence
            .stored_rows(&session)
            .iter()
            .any(|row| row.starts_with("pending") && row.contains("durable direct evidence"))
    );
    assert!(
        requests.try_recv().is_err(),
        "a refused report cannot release the parent"
    );
    revived.persistence.allow_sqlite_pending_writes();
    drop(handles);
    revived.host.shutdown().await;

    let (again, mut requests) = held_over(&revived);
    let mut client = Client::attach(&again.host, &session).await;
    assert_eq!(stored_count(&again, &session, "sub_agent_end"), 1);
    assert!(
        requests.try_recv().is_err(),
        "finalizing a saved response needs no inference"
    );
    command(&again, &session, Command::Continue).await;
    let parent = next(&mut requests).await;
    assert_ne!(parent.cache_key, Some(format!("{session}:sub:1")));
    assert_eq!(
        said(&parent)
            .iter()
            .filter(|text| text.contains("durable direct evidence"))
            .count(),
        1
    );
    assert_eq!(main_notices(&again, &session).await.len(), 1);
    parent.answer(finalized_text_message("done"));
    client.pump_until_idle().await;
    again.host.shutdown().await;
}

/// A sub-agent whose stored run cannot be read does not fail the open. The
/// session opens without it, its first client is told once, and a healthy
/// sub-agent that left a recorded task is restored with it.
#[tokio::test]
async fn an_open_skips_a_damaged_sub_agent_and_restores_the_others() {
    let scratch = TempDir::new().unwrap();
    let gate = scratch.path().join("gate");
    let harness = Harness::new(vec![
        calling(
            "delegating",
            "call-first",
            "agent",
            serde_json::json!({"task": "look into it"}),
        ),
        finalized_text_message("the first found nothing"),
        calling(
            "delegating again",
            "call-second",
            "agent",
            serde_json::json!({"task": "run it"}),
        ),
        calling(
            "backgrounding it",
            "call-bash",
            "bash",
            serde_json::json!({
                "command": super::tasks::gated(&gate),
                "run_in_background": true,
                "description": "background"
            }),
        ),
        finalized_text_message("the second started it"),
        finalized_text_message("both delegated"),
    ]);
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "delegate it twice").await;
    client.pump_until_idle().await;
    let recorded = harness.persistence.recorded_tasks(&session);
    let [(task, _)] = recorded[..] else {
        panic!("one task: {recorded:?}");
    };
    // A reopen's window starts after the runs: a damaged record the window
    // holds fails the read of the session itself.
    {
        let handles = harness.host.local_handles(&session).await.unwrap();
        later_compacted(&mut *handles.log.lock().await);
    }
    let stored = harness.stored(&session);
    let before = stored
        .as_array()
        .unwrap()
        .iter()
        .find(|record| {
            record["message"]["role"] == "user" && record.to_string().contains("delegate it twice")
        })
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    harness.host.shutdown().await;
    harness.persistence.damage_sub_agent(&session, 1);
    let working = |left: &aj_session::LeftSubAgent| (left.agent_id, left.working);
    assert_eq!(
        left(&harness, &session)
            .iter()
            .map(working)
            .collect::<Vec<_>>(),
        [(1, true), (2, false)],
        "the open has both sub-agents to look at"
    );

    // The wake the task's end starts on the second sub-agent.
    let revived = harness.revive(vec![finalized_text_message("noted")]);
    let mut stream = revived
        .host
        .attach(&[AttachRequest {
            session: session.clone(),
            cursor: None,
        }])
        .await
        .expect("the session opens");
    let block = frames_until(&mut stream, "caught_up", |frame| {
        matches!(frame, Frame::CaughtUp { .. })
    })
    .await;
    assert!(
        !block
            .iter()
            .any(|frame| matches!(frame, Frame::Error { .. })),
        "{block:?}"
    );
    // The notice is released after the block.
    let unrestored = |frame: &Frame| {
        matches!(frame, Frame::Event { event, .. } if matches!(event.known(),
            Some(AgentEvent::Notice { text, .. })
                if text.contains("Sub-agent 1 could not be restored")))
    };
    frames_until(&mut stream, "the notice", unrestored).await;

    let handles = revived.host.local_handles(&session).await.unwrap();
    assert_eq!(handles.registry.ids(), [2], "the healthy one is live");
    let tasks = super::tasks::registry(&revived, &session).await;
    let summary = tasks.summary(task).expect("its task is tracked again");
    assert_eq!(summary.status, TaskStatus::Running);
    assert_eq!(summary.owner, AgentId::Sub(2));
    // A prompt to the damaged one is refused and the session stays up.
    let prompt = Command::Prompt {
        agent: AgentId::Sub(1),
        content: vec![UserContent::text("still there?")],
    };
    let refused = revived.host.command(&session, prompt).await;
    assert!(
        matches!(refused, Err(HostError::Internal(_))),
        "{refused:?}"
    );

    std::fs::write(&gate, "").unwrap();
    let ended = bounded("the task to end", tasks.wait_terminal(task)).await;
    assert_eq!(ended, Some(TaskStatus::Exited(Some(0))));
    super::tasks::quiet(&revived, &session).await;
    let tip = handles.log.lock().await.head().cloned().unwrap();
    command(
        &revived,
        &session,
        Command::Head {
            target: HeadTarget::Before(before),
            changes: Default::default(),
        },
    )
    .await;
    command(
        &revived,
        &session,
        Command::Head {
            target: HeadTarget::Entry(tip),
            changes: Default::default(),
        },
    )
    .await;
    assert!(
        !handles.journal.is_closed(),
        "the damaged child must not stop a branch switch"
    );
    assert!(handles.registry.get(1).is_none());
    drop(handles);
    revived.host.shutdown().await;

    // The branch restoration warns once more, not on unrelated events.
    let mut warned = 0;
    while let Some(frame) = bounded("the stream to close", stream.recv()).await {
        warned += usize::from(unrestored(&frame));
    }
    assert_eq!(warned, 1);
}

/// A run cancelled with its parent's turn was ended by its host: it has
/// its end record, and its turn ended in its process. The next open
/// picks up the work it left, and does not close it again as interrupted
/// or tell its parent so.
#[tokio::test]
async fn a_run_cancelled_with_its_parents_turn_is_not_closed_again_as_interrupted() {
    let (harness, mut requests) = held();
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "delegate it").await;
    next(&mut requests).await.answer(calling(
        "delegating",
        "call-sub",
        "agent",
        serde_json::json!({"task": "look into it"}),
    ));
    let _running = next(&mut requests).await;
    // Pending work is what has the next open look at the run at all.
    resume(&harness, &session, 1, "also check the logs").await;
    let cancel = Command::Cancel {
        agent: AgentId::Main,
    };
    command(&harness, &session, cancel).await;
    client.pump_until_idle().await;
    harness.host.shutdown().await;
    assert_eq!(stored_count(&harness, &session, "sub_agent_end"), 1);
    assert_eq!(
        left(&harness, &session),
        [aj_session::LeftSubAgent {
            agent_id: 1,
            working: false
        }],
        "the run left work, and its turn ended in its process"
    );

    let revived = harness.revive(Vec::new());
    let handles = revived.host.local_handles(&session).await.unwrap();
    assert_eq!(handles.registry.ids(), [1], "built to receive its work");
    assert_eq!(stored_count(&revived, &session, "sub_agent_end"), 1);
    assert_eq!(waiting_notices(&handles.journal, AgentId::Main), 0);
    drop(handles);
    revived.host.shutdown().await;
}

/// A turn the user starts on a sub-agent whose run ended is stored as
/// working while it runs, so a host that dies during it leaves the
/// sub-agent's thread working. The resume policy treats it as it
/// treats the main agent's: the next open builds the sub-agent, tells the
/// user, starts nothing, and `continue` resumes the turn. No second end
/// record is written and the parent hears nothing.
#[tokio::test]
async fn a_sub_agents_interrupted_turn_waits_for_continue_as_the_main_agents_does() {
    let (harness, session) = delegated().await;
    harness.host.shutdown().await;
    assert_eq!(left(&harness, &session), []);
    let (revived, mut requests) = held_over(&harness);
    resume(&revived, &session, 1, "what did you find?").await;
    let _running = next(&mut requests).await;

    let (third, mut requests, _store) = crashed(revived, &session).await;
    let working = [aj_session::LeftSubAgent {
        agent_id: 1,
        working: true,
    }];
    assert_eq!(left(&third, &session), working);
    let mut stream = third
        .host
        .attach(&[attach_request(&session)])
        .await
        .unwrap();
    let waits = |frame: &Frame| {
        matches!(frame, Frame::Event { event, .. } if matches!(event.known(),
            Some(AgentEvent::Notice { text, .. })
                if text.contains("Sub-agent 1's last turn did not finish")))
    };
    frames_until(&mut stream, "the notice", waits).await;
    let handles = third.host.local_handles(&session).await.unwrap();
    assert_eq!(handles.registry.ids(), [1], "built to be continued");
    assert_eq!(waiting_notices(&handles.journal, AgentId::Main), 0);
    drop(handles);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(requests.try_recv().is_err(), "the open starts no turn");
    // The turn stays stored as working, which is what an open reads.
    third.host.shutdown().await;
    assert_eq!(left(&third, &session), working);

    let (fourth, mut requests) = held_over(&third);
    let mut client = Client::attach(&fourth.host, &session).await;
    command(&fourth, &session, Command::Continue).await;
    let inference = next(&mut requests).await;
    let said = said(&inference);
    assert_eq!(said.first().map(String::as_str), Some("look into it"));
    assert!(said.contains(&"what did you find?".to_string()), "{said:?}");
    inference.answer(finalized_text_message("found it"));
    sub_idle(&fourth, &mut client, 1).await;
    let again = fourth.host.command(&session, Command::Continue).await;
    assert!(again.is_err(), "nothing is left to continue");
    assert_eq!(stored_count(&fourth, &session, "sub_agent_end"), 1);
    assert!(main_notices(&fourth, &session).await.is_empty());
    fourth.host.shutdown().await;
    assert_eq!(left(&fourth, &session), []);
}

/// A tool call the dead host left open on a sub-agent's thread is
/// answered by the next open, so the sub-agent it builds sends the model
/// the call with a result.
#[tokio::test]
async fn a_run_stored_idle_has_its_open_tool_call_answered() {
    let (harness, session) = delegated().await;
    harness.host.shutdown().await;
    let (revived, mut requests) = held_over(&harness);
    resume(&revived, &session, 1, "what did you find?").await;
    let _running = next(&mut requests).await;
    // The process dies after the model's call is stored and before its
    // result is.
    {
        let handles = revived.host.local_handles(&session).await.unwrap();
        let mut log = handles.log.lock().await;
        let call = calling("reading", "call-open", "read_file", serde_json::json!({}));
        let call = aj_session::LogEntryKind::Message {
            message: aj_agent::message::AgentMessage::wire(Message::Assistant(call)),
        };
        log.append(aj_agent::events::AgentId::Sub(1), call)
            .expect("append the call");
    }
    let (third, mut requests, _store) = crashed(revived, &session).await;
    let handles = third.host.local_handles(&session).await.unwrap();
    assert_eq!(
        handles.registry.ids(),
        [1],
        "its turn waits to be continued"
    );
    drop(handles);

    let mut client = Client::attach(&third.host, &session).await;
    resume(&third, &session, 1, "carry on").await;
    let inference = next(&mut requests).await;
    let answered = inference.context.messages.iter().any(|message| {
        matches!(message, Message::ToolResult(result) if result.tool_call_id == "call-open")
    });
    assert!(answered, "{:?}", inference.context.messages);
    inference.answer(finalized_text_message("found it"));
    sub_idle(&third, &mut client, 1).await;
    third.host.shutdown().await;
}

/// A wake that finds nothing to deliver starts no turn, so it stores
/// nothing. The same wake with a notice to deliver runs a turn, which
/// stores its entries and nothing else.
#[tokio::test]
async fn a_wake_with_nothing_to_deliver_writes_nothing() {
    let mut script = sub_agent_turn();
    script.push(finalized_text_message("noted"));
    let harness = Harness::new(script);
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "delegate it").await;
    client.pump_until_idle().await;
    let handles = harness.host.local_handles(&session).await.unwrap();
    assert_eq!(handles.registry.ids(), [1], "a live sub-agent to wake");

    // A task's end wakes its owner, whether or not it left a notice.
    let wake = |owner: AgentId| {
        let (agent, host, session) = (Arc::clone(&handles.agent), &harness.host, &session);
        async move {
            let ended = AgentEvent::TaskEnd {
                agent_id: owner,
                task_id: 99,
                call_id: "call-none".into(),
                status: TaskStatus::Exited(Some(0)),
                label: "nothing".into(),
            };
            agent.lock().await.emit_event(ended).await;
            // A command is answered after the events before it are folded.
            let folded = host.command(session, Command::Queue(QueueOp::Clear)).await;
            folded.expect("a command");
        }
    };
    let writes = || harness.persistence.committed_writes();
    let before = writes();
    for owner in [AgentId::Main, AgentId::Sub(1)] {
        wake(owner).await;
        super::tasks::quiet(&harness, &session).await;
    }
    assert_eq!(writes(), before, "a wake that started no turn wrote");

    // A notification that waits is taken by the wake.
    handles
        .task_registry
        .push_notice(aj_agent::tool::TaskNotice {
            owner: AgentId::Main,
            task_id: 98,
            kind: aj_agent::tool::TaskKind::Bash {
                command: "make".into(),
            },
            label: "make".into(),
            status: TaskStatus::Exited(Some(0)),
            body: "exit 0".into(),
        });
    let before = writes();
    wake(AgentId::Main).await;
    super::tasks::quiet(&harness, &session).await;
    // The notice and the answer. The turn's state rides on them.
    assert_eq!(writes(), before + 2);
    assert_eq!(main_notices(&harness, &session).await.len(), 1);
    drop(handles);
    harness.host.shutdown().await;
}

/// Two parallel `agent` calls with the same task spawn two sub-agents. The
/// process dies while the first still runs, and after the end of the
/// second's run is stored but before its call has its result. The next
/// host answers each call for the sub-agent that call spawned: the one
/// whose run ended gets its report, and the other retains its outstanding assignment.
///
/// A host stores a run's end and its call's result one after the other,
/// with nothing a test can hold between them. So the host here dies
/// with both runs open, and the test stores the end of the second run
/// as that host would have.
#[tokio::test]
async fn a_spawning_call_is_answered_for_the_sub_agent_it_spawned() {
    let (harness, mut requests) = held();
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "delegate it twice").await;
    let task = serde_json::json!({"task": "look into it"});
    let mut twice = calling("delegating", "call-a", "agent", task.clone());
    let again = calling("", "call-b", "agent", task);
    let calls = again.content.into_iter();
    twice
        .content
        .extend(calls.filter(|block| matches!(block, AssistantContent::ToolCall(_))));
    next(&mut requests).await.answer(twice);

    // Both sub-agents' first inferences, told apart by their cache keys.
    let (one, other) = (next(&mut requests).await, next(&mut requests).await);
    let of = |n: usize| Some(format!("{session}:sub:{n}"));
    let (first, second) = if one.cache_key == of(1) {
        (one, other)
    } else {
        (other, one)
    };
    assert_eq!((&first.cache_key, &second.cache_key), (&of(1), &of(2)));
    let mut spawns = 0;
    let both_spawned = |frame: &Frame| {
        let placed = placed(std::slice::from_ref(frame));
        let spawn = |placed: &&aj_session::PlacedEntry| {
            matches!(
                placed.entry.entry,
                aj_session::LogEntryKind::SubAgentSpawn { .. }
            )
        };
        spawns += placed.iter().filter(spawn).count();
        spawns == 2
    };
    let frames = frames_until(&mut client.stream, "both spawn entries", both_spawned).await;
    // Which call spawned which sub-agent, as the spawn entries say.
    let spawned_by: BTreeMap<usize, String> = placed(&frames)
        .into_iter()
        .filter_map(|placed| match (&placed.entry.entry, placed.entry.agent()) {
            (
                aj_session::LogEntryKind::SubAgentSpawn {
                    call_id: Some(call),
                    ..
                },
                Some(AgentId::Sub(n)),
            ) => Some((n, call.clone())),
            _ => None,
        })
        .collect();
    let mut calls: Vec<&str> = spawned_by.values().map(String::as_str).collect();
    calls.sort_unstable();
    assert_eq!(calls, ["call-a", "call-b"], "{spawned_by:?}");

    let (revived, _requests, _store) = crashed(harness, &session).await;
    {
        let mut log = SessionLog::resume(&revived.persistence, &session).unwrap();
        let completed = aj_agent::events::SubAgentConclusion::Completed;
        log.append_subagent_end(2, completed, "the second found it", None)
            .expect("store the end of the second run")
            .expect("the second sub-agent has a thread");
    }
    let handles = revived.host.local_handles(&session).await.unwrap();
    let answer = |call: &str| -> String {
        let stored = revived.stored(&session);
        let records = stored.as_array().expect("records").iter();
        let answers: Vec<String> = records
            .map(|record| record.to_string())
            .filter(|record| record.contains(&format!(r#""tool_call_id":"{call}""#)))
            .collect();
        assert_eq!(answers.len(), 1, "{answers:?}");
        answers[0].clone()
    };
    let finished = answer(&spawned_by[&2]);
    assert!(
        finished.contains("Sub-agent 2 ended its run")
            && finished.contains("the second found it")
            && !finished.contains("interrupted")
            && !finished.contains("Sub-agent 1"),
        "{finished}"
    );
    let interrupted = answer(&spawned_by[&1]);
    assert!(
        interrupted.contains("Sub-agent 1's assignment remains outstanding")
            && interrupted.contains("Do not delegate")
            && !interrupted.contains("Sub-agent 2"),
        "{interrupted}"
    );
    assert_eq!(stored_count(&revived, &session, "sub_agent_end"), 1);
    drop((handles, first));
    revived.host.shutdown().await;
}

/// A sub-agent built from its stored run counts usage on from what the run
/// stored, as the main agent does.
#[tokio::test]
async fn a_sub_agent_of_an_earlier_host_continues_its_stored_usage() {
    let mut script = sub_agent_turn();
    script[1] = finalized_text_message_with_usage("the sub found nothing", 7);
    let harness = Harness::new(script);
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "delegate it").await;
    client.pump_until_idle().await;
    harness.host.shutdown().await;

    let revived = harness.revive(vec![finalized_text_message_with_usage("still nothing", 5)]);
    let handles = revived.host.local_handles(&session).await.unwrap();
    let mut client = Client::attach(&revived.host, &session).await;
    resume(&revived, &session, 1, "what did you find?").await;
    sub_idle(&revived, &mut client, 1).await;
    let sub = handles.registry.get(1).expect("the sub-agent was built");
    assert_eq!(sub.lock().await.accumulated_usage().input, 12);
    revived.host.shutdown().await;
}

/// What a main turn with `subs` foreground sub-agent turns, one after the
/// other, costs in frames: the `state` frames, the `AgentStart` and
/// `AgentEnd` events, and the stream deltas.
async fn turn_frames(subs: usize) -> (usize, usize, usize) {
    let mut script = Vec::new();
    for n in 0..subs {
        script.push(calling(
            "delegating that",
            &format!("call-sub-{n}"),
            "agent",
            serde_json::json!({"task": "look into it"}),
        ));
        script.push(finalized_text_message("the sub found nothing at all"));
    }
    script.push(finalized_text_message("nothing to report, in many deltas"));
    // One character per delta, so a frame per delta would show.
    let harness = Harness::with_provider(scripted(script, 1, Duration::ZERO));
    let session = harness.create().await;
    let mut stream = harness
        .host
        .attach(&[attach_request(&session)])
        .await
        .expect("attach");
    frames_until(&mut stream, "caught_up", |frame| {
        matches!(frame, Frame::CaughtUp { .. })
    })
    .await;
    harness.prompt(&session, "delegate it").await;
    let frames = until_idle(&mut stream).await;
    let states = frames
        .iter()
        .filter(|frame| matches!(frame, Frame::State { .. }))
        .count();
    let events = events(&frames);
    let brackets = events
        .iter()
        .filter(|event| {
            matches!(
                event,
                AgentEvent::AgentStart { .. } | AgentEvent::AgentEnd { .. }
            )
        })
        .count();
    let deltas = events
        .iter()
        .filter(|event| matches!(event, AgentEvent::MessageUpdate { .. }))
        .count();
    harness.host.shutdown().await;
    (states, brackets, deltas)
}

/// A `state` frame is published when what it says changes, and which
/// agents run changes at a turn's start and end only. So a sub-agent's turn
/// costs a bounded number of `state` frames beside its two lifecycle
/// events, however much it streams.
///
/// A queue coalesces `state` frames, so a stream shows at most what was
/// published and this bounds from above only. That no frame is published
/// for a stream delta or for tool progress is the driver's rule: it
/// refreshes the state for neither.
#[tokio::test]
async fn a_sub_agent_turn_costs_a_bounded_number_of_state_frames() {
    for subs in [0, 1, 3] {
        let (states, brackets, _deltas) = turn_frames(subs).await;
        assert_eq!(brackets, 2 + 2 * subs, "a start and an end per turn");
        // The main turn's start and end, and for each sub-agent: its
        // turn's start, its turn's end, and the end of its assignment.
        assert!(states <= 2 + 3 * subs, "{states} for {subs} sub-agents");
    }
}

#[tokio::test]
async fn continue_resumes_foreground_and_background_children_together() {
    let (harness, mut requests) = held();
    let session = harness.create().await;
    harness.prompt(&session, "delegate both").await;
    let mut calls = calling(
        "delegate",
        "foreground",
        "agent",
        serde_json::json!({"task":"foreground task"}),
    );
    calls.content.extend(
        calling(
            "",
            "background",
            "agent",
            serde_json::json!({"task":"background task", "run_in_background":true}),
        )
        .content
        .into_iter()
        .filter(|block| matches!(block, AssistantContent::ToolCall(_))),
    );
    next(&mut requests).await.answer(calls);
    let _first = next(&mut requests).await;
    let _second = next(&mut requests).await;
    harness.host.shutdown().await;
    let (revived, mut requests) = held_over(&harness);
    let mut client = Client::attach(&revived.host, &session).await;
    assert!(requests.try_recv().is_err());
    command(&revived, &session, Command::Continue).await;
    let first = next(&mut requests).await;
    let second = next(&mut requests).await;
    let (foreground, background) = if said(&first).contains(&"foreground task".to_owned()) {
        (first, second)
    } else {
        (second, first)
    };
    assert!(said(&foreground).contains(&"foreground task".to_owned()));
    assert!(said(&background).contains(&"background task".to_owned()));
    // Foreground completion releases the parent without waiting for the
    // background child. The latter still owes its independent notification.
    foreground.answer(finalized_text_message("foreground report"));
    let parent = next(&mut requests).await;
    assert!(
        said(&parent)
            .iter()
            .any(|text| text.contains("foreground report"))
    );
    parent.answer(finalized_text_message("foreground handled"));
    client.pump_until_idle().await;
    background.answer(finalized_text_message("background report"));
    let parent = next(&mut requests).await;
    assert!(
        said(&parent)
            .iter()
            .any(|text| text.contains("background report"))
    );
    parent.answer(finalized_text_message("both handled"));
    client.pump_until_idle().await;
    assert_eq!(stored_count(&revived, &session, "sub_agent_spawn"), 2);
    assert_eq!(stored_count(&revived, &session, "sub_agent_end"), 2);
    assert_eq!(main_notices(&revived, &session).await.len(), 2);
    revived.host.shutdown().await;
}

#[tokio::test]
async fn continue_recovers_a_spawn_before_its_first_prompt() {
    let (harness, _) = held();
    let session = harness.create().await;
    let handles = harness.host.local_handles(&session).await.unwrap();
    {
        let mut log = handles.log.lock().await;
        let entry = log
            .append(
                AgentId::Main,
                aj_session::LogEntryKind::Message {
                    message: aj_agent::message::AgentMessage::wire(Message::User(
                        aj_models::types::UserMessage::text("delegate"),
                    )),
                },
            )
            .unwrap();
        log.append_subagent_spawn(
            1,
            entry.id,
            "original assignment",
            "agent",
            None,
            true,
            &settings(),
        )
        .unwrap();
    }
    harness.host.shutdown().await;
    let (revived, mut requests) = held_over(&harness);
    let handles = revived.host.local_handles(&session).await.unwrap();
    assert_eq!(
        handles.journal.turn(AgentId::Sub(1)),
        aj_session::TurnState::Interrupted
    );
    assert!(requests.try_recv().is_err());
    command(&revived, &session, Command::Continue).await;
    let first = next(&mut requests).await;
    let second = next(&mut requests).await;
    let (child, parent) = if first.cache_key == Some(format!("{session}:sub:1")) {
        (first, second)
    } else {
        (second, first)
    };
    assert!(said(&child).contains(&"original assignment".to_owned()));
    parent.answer(finalized_text_message("waiting for child"));
    child.answer(finalized_text_message("assignment done"));
    let report = next(&mut requests).await;
    assert!(
        said(&report)
            .iter()
            .any(|text| text.contains("assignment done"))
    );
    report.answer(finalized_text_message("done"));
    revived.host.shutdown().await;
}

#[tokio::test]
async fn recovery_delivers_the_saved_report_even_after_context_compaction() {
    let (harness, session, _running) = background_run().await;
    harness.host.shutdown().await;
    {
        let mut log = SessionLog::resume(&harness.persistence, &session).unwrap();
        log.append(
            AgentId::Sub(1),
            aj_session::LogEntryKind::Message {
                message: aj_agent::message::AgentMessage::wire(Message::Assistant(
                    finalized_text_message("the original report"),
                )),
            },
        )
        .unwrap();
        let kept = log
            .append(
                AgentId::Sub(1),
                aj_session::LogEntryKind::ThinkingChange {
                    level: "off".into(),
                },
            )
            .unwrap();
        log.append_compaction(
            AgentId::Sub(1),
            "summary without the report".into(),
            kept.id,
            vec![],
            1,
            None,
            None,
            Default::default(),
        )
        .unwrap();
        let run = log
            .branch(AgentId::Sub(1))
            .unwrap()
            .agent_branch(AgentId::Sub(1))
            .unwrap();
        assert!(
            !serde_json::to_string(&run.agent_messages())
                .unwrap()
                .contains("the original report"),
            "the report is outside model context"
        );
    }
    let (revived, mut requests) = held_over(&harness);
    let mut client = Client::attach(&revived.host, &session).await;
    assert!(requests.try_recv().is_err());
    assert_eq!(stored_count(&revived, &session, "sub_agent_end"), 1);
    command(&revived, &session, Command::Continue).await;
    let parent = next(&mut requests).await;
    assert_ne!(
        parent.cache_key,
        Some(format!("{session}:sub:1")),
        "the child must not run again"
    );
    assert!(
        said(&parent)
            .iter()
            .any(|text| text.contains("the original report"))
    );
    parent.answer(finalized_text_message("report received"));
    client.pump_until_idle().await;
    revived.host.shutdown().await;
}

#[tokio::test]
async fn a_completed_stop_reason_with_a_tool_call_is_still_interrupted_work() {
    let (harness, session, _running) = background_run().await;
    harness.host.shutdown().await;
    {
        let mut log = SessionLog::resume(&harness.persistence, &session).unwrap();
        let mut call = calling(
            "checking",
            "unfinished",
            "bash",
            serde_json::json!({"command":"echo do-not-repeat"}),
        );
        call.stop_reason = StopReason::Stop;
        log.append(
            AgentId::Sub(1),
            aj_session::LogEntryKind::Message {
                message: aj_agent::message::AgentMessage::wire(Message::Assistant(call)),
            },
        )
        .unwrap();
    }
    let (revived, mut requests) = held_over(&harness);
    let handles = revived.host.local_handles(&session).await.unwrap();
    assert_eq!(
        handles.journal.turn(AgentId::Sub(1)),
        aj_session::TurnState::Interrupted
    );
    assert_eq!(stored_count(&revived, &session, "sub_agent_end"), 0);
    let mut client = Client::attach(&revived.host, &session).await;
    command(&revived, &session, Command::Continue).await;
    let child = next(&mut requests).await;
    assert!(
        child
            .context
            .messages
            .iter()
            .any(|message| matches!(message,
        Message::ToolResult(result) if result.tool_call_id == "unfinished" && result.is_error))
    );
    child.answer(finalized_text_message("checked effects"));
    let parent = next(&mut requests).await;
    assert!(
        said(&parent)
            .iter()
            .any(|text| text.contains("checked effects"))
    );
    parent.answer(finalized_text_message("done"));
    client.pump_until_idle().await;
    revived.host.shutdown().await;
}

async fn interrupted_foreground() -> (Harness, String) {
    let (harness, mut requests) = held();
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "first thought").await;
    next(&mut requests)
        .await
        .answer(finalized_text_message("thought"));
    client.pump_until_idle().await;
    harness.prompt(&session, "delegate it").await;
    next(&mut requests).await.answer(calling(
        "delegating",
        "call-sub",
        "agent",
        serde_json::json!({"task":"look into it"}),
    ));
    let _child = next(&mut requests).await;
    harness.host.shutdown().await;
    (harness, session)
}

#[tokio::test]
async fn a_head_switch_restores_assignments_before_any_parent_prompt() {
    let (harness, session) = interrupted_foreground().await;
    let (revived, mut requests) = held_over(&harness);
    let handles = revived.host.local_handles(&session).await.unwrap();
    let tip = handles.log.lock().await.head().cloned().unwrap();
    let stored = revived.stored(&session);
    let before = stored
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|record| {
            record["message"]["role"] == "user" && record.to_string().contains("delegate it")
        })
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    command(
        &revived,
        &session,
        Command::Cancel {
            agent: AgentId::Main,
        },
    )
    .await;
    assert!(
        handles.registry.assignment(1).is_some(),
        "cancelling an idle Main is a no-op"
    );
    command(
        &revived,
        &session,
        Command::Head {
            target: HeadTarget::Before(before),
            changes: Default::default(),
        },
    )
    .await;
    assert!(handles.registry.assignment(1).is_none());
    command(
        &revived,
        &session,
        Command::Head {
            target: HeadTarget::Entry(tip),
            changes: Default::default(),
        },
    )
    .await;
    assert!(
        handles.registry.assignment(1).is_some(),
        "the branch restores ownership before Continue"
    );
    assert!(requests.try_recv().is_err());
    let mut client = Client::attach(&revived.host, &session).await;
    revived.prompt(&session, "use the existing child").await;
    assert!(requests.try_recv().is_err());
    command(&revived, &session, Command::Continue).await;
    let child = next(&mut requests).await;
    assert_eq!(child.cache_key, Some(format!("{session}:sub:1")));
    child.answer(finalized_text_message("branch report"));
    let parent = next(&mut requests).await;
    assert!(
        said(&parent)
            .iter()
            .any(|text| text.contains("branch report"))
    );
    parent.answer(finalized_text_message("received"));
    client.pump_until_idle().await;
    revived.host.shutdown().await;
}

#[tokio::test]
async fn recovery_delivers_a_failed_turn_whose_run_end_was_not_saved() {
    let (harness, session) = interrupted_foreground().await;
    let (revived, mut requests) = held_over(&harness);
    let handles = revived.host.local_handles(&session).await.unwrap();
    command(&revived, &session, Command::Continue).await;
    let child = next(&mut requests).await;
    assert_eq!(child.cache_key, Some(format!("{session}:sub:1")));
    revived.persistence.refuse_sqlite_pending_writes();
    let mut failed = finalized_text_message("partial");
    failed.stop_reason = StopReason::Error;
    failed.error = Some(AssistantError::new(
        ErrorCategory::InvalidRequest,
        "provider refused the request",
    ));
    child.answer(failed);
    eventually("the report transaction to fail", || {
        handles.journal.is_closed()
    })
    .await;
    revived.persistence.allow_sqlite_pending_writes();
    assert_eq!(stored_count(&revived, &session, "sub_agent_end"), 0);
    revived.host.shutdown().await;
    let (again, mut requests) = held_over(&revived);
    let mut client = Client::attach(&again.host, &session).await;
    assert!(requests.try_recv().is_err());
    assert_eq!(stored_count(&again, &session, "sub_agent_end"), 1);
    command(&again, &session, Command::Continue).await;
    let parent = next(&mut requests).await;
    assert_ne!(
        parent.cache_key,
        Some(format!("{session}:sub:1")),
        "a recorded terminal failure is delivered, not rerun"
    );
    assert!(
        said(&parent)
            .iter()
            .any(|text| text.contains("provider refused the request"))
    );
    parent.answer(finalized_text_message("failure received"));
    client.pump_until_idle().await;
    assert_eq!(main_notices(&again, &session).await.len(), 1);
    again.host.shutdown().await;
}

#[tokio::test]
async fn an_interrupted_background_assignment_can_be_killed_without_resuming_it() {
    let (harness, session, _running) = background_run().await;
    harness.host.shutdown().await;
    let (revived, mut requests) = held_over(&harness);
    let handles = revived.host.local_handles(&session).await.unwrap();
    assert_eq!(
        handles.journal.turn(AgentId::Sub(1)),
        aj_session::TurnState::Interrupted
    );
    let mut client = Client::attach(&revived.host, &session).await;
    command(
        &revived,
        &session,
        Command::KillAgent {
            agent: AgentId::Sub(1),
        },
    )
    .await;
    let parent = next(&mut requests).await;
    assert_ne!(parent.cache_key, Some(format!("{session}:sub:1")));
    assert!(
        said(&parent)
            .iter()
            .any(|text| text.contains("cancelled by user"))
    );
    parent.answer(finalized_text_message("killed"));
    client.pump_until_idle().await;
    assert_eq!(
        handles.journal.turn(AgentId::Sub(1)),
        aj_session::TurnState::Stopped
    );
    assert_eq!(stored_count(&revived, &session, "sub_agent_end"), 1);
    revived.host.shutdown().await;
}

#[tokio::test]
async fn cancelling_manual_compaction_keeps_restored_foreground_assignments() {
    let (harness, session) = interrupted_foreground().await;
    let (revived, mut requests) = held_over(&harness);
    revived.config.lock().unwrap().compact_keep_recent = 1;
    let handles = revived.host.local_handles(&session).await.unwrap();
    let mut client = Client::attach(&revived.host, &session).await;
    assert!(handles.registry.assignment(1).is_some());
    command(&revived, &session, Command::Compact { instructions: None }).await;
    let compaction = next(&mut requests).await;
    command(
        &revived,
        &session,
        Command::Cancel {
            agent: AgentId::Main,
        },
    )
    .await;
    compaction.finish_cancelled();
    client.pump_until_idle().await;
    assert!(
        handles.registry.assignment(1).is_some(),
        "compaction never owned the assignment"
    );
    assert_eq!(
        handles.journal.turn(AgentId::Sub(1)),
        aj_session::TurnState::Interrupted
    );
    assert_eq!(stored_count(&revived, &session, "sub_agent_end"), 0);
    assert!(requests.try_recv().is_err());
    revived.host.shutdown().await;
}
