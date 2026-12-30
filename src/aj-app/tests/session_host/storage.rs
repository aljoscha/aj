//! What a reopened SQLite session leaves in the store and what it saves for
//! a restart, observed through the host.

use super::*;
use aj_agent::message::AgentMessage;
use aj_models::types::{AssistantContent, Message, ToolCall, ToolResultMessage, UserMessage};

const TURNS: usize = 300;

#[tokio::test]
async fn opening_only_a_fork_does_not_settle_original_mains_turn() {
    let h = Harness::new(Vec::new());
    let mut log = ThreadLog::create(&h.persistence).unwrap();
    let message = |text| aj_session::LogEntryKind::Message {
        message: AgentMessage::wire(Message::Assistant(finalized_text_message(text))),
    };
    let at = log
        .append(AgentId::Main, message("Main finished"))
        .unwrap()
        .id;
    let main = log.thread_id().unwrap();
    let fork = log.fork(&at, vec![message("fork finished")], None).unwrap();
    log.set_turn(AgentId::Main, aj_session::TurnState::Working)
        .unwrap();
    ThreadLog::open_thread(&h.persistence, log.session_id(), fork)
        .unwrap()
        .set_turn(AgentId::Main, aj_session::TurnState::Working)
        .unwrap();
    let id = log.session_id().to_owned();
    drop(log);
    assert!(
        h.persistence
            .thread_summaries(&id)
            .unwrap()
            .iter()
            .all(|row| row.has_open_turn)
    );
    let address = aj_wire::ThreadAddress {
        session: id.clone(),
        thread: fork,
    };
    let handles = h.host.thread_local_handles(address.thread).await.unwrap();
    assert_eq!(
        handles.journal.lock().await.turn(AgentId::Main),
        aj_session::TurnState::Idle
    );
    let rows = h.host.sessions().await.unwrap();
    let threads = &rows
        .sessions
        .iter()
        .find(|row| row.id == id)
        .unwrap()
        .threads;
    let main = threads.iter().find(|row| row.id == main).unwrap();
    assert!(!main.live);
    assert!(
        main.interrupted,
        "opening a sibling must leave Main's working marker untouched"
    );
    h.host.shutdown().await;
}

#[tokio::test]
async fn metadata_does_not_bind_or_recover_an_unopened_sibling() {
    let h = Harness::new(Vec::new());
    let mut log = ThreadLog::create(&h.persistence).unwrap();
    let message = |message| aj_session::LogEntryKind::Message {
        message: AgentMessage::wire(message),
    };
    let root = log
        .append(
            AgentId::Main,
            message(Message::User(UserMessage::text("root"))),
        )
        .unwrap()
        .id;
    let fork = log
        .fork(
            &root,
            vec![
                message(Message::User(UserMessage::text("fork"))),
                message(Message::Assistant(finalized_text_message(
                    "finished answer",
                ))),
            ],
            None,
        )
        .unwrap();
    // A real crash can leave a Working marker after the final response.
    // Opening the fork would settle this completed transcript to Idle.
    ThreadLog::open_thread(&h.persistence, log.session_id(), fork)
        .unwrap()
        .set_turn(AgentId::Main, aj_session::TurnState::Working)
        .unwrap();
    let id = log.session_id().to_owned();
    drop(log);
    let _main = h.host.local_handles(&id).await.unwrap();
    let address = aj_wire::ThreadAddress {
        session: id.clone(),
        thread: fork,
    };
    for command in [
        Command::Tag {
            tag: Some("cold sibling".into()),
        },
        Command::Archive { archived: true },
    ] {
        assert!(
            h.persistence
                .thread_summaries(&id)
                .unwrap()
                .iter()
                .find(|row| row.id == fork)
                .unwrap()
                .has_open_turn
        );
        h.host
            .thread_command(address.thread, command)
            .await
            .unwrap();
        assert!(
            h.persistence
                .thread_summaries(&id)
                .unwrap()
                .iter()
                .find(|row| row.id == fork)
                .unwrap()
                .has_open_turn
        );
        let rows = h.host.sessions().await.unwrap();
        let row = rows
            .sessions
            .iter()
            .find(|row| row.id == id)
            .unwrap()
            .threads
            .iter()
            .find(|row| row.id == fork)
            .unwrap();
        assert!(!row.live);
        assert!(row.interrupted);
    }
    assert_eq!(
        h.persistence.read_thread_tag(&id, fork).unwrap().as_deref(),
        Some("cold sibling")
    );
    assert!(h.persistence.read_thread_archived(&id, fork).unwrap());
    h.host.shutdown().await;
}

/// A saved session whose last compaction is older than its display tail.
/// Each turn is a prompt, a tool call and its output. Reopened from SQLite,
/// the turns before the compaction's first kept one stay in the store.
/// Returns the session id and the id of each turn's prompt.
fn compacted_long_ago(persistence: &ProjectSessions) -> (String, Vec<String>) {
    let mut log = ThreadLog::create(persistence).unwrap();
    let add = |log: &mut ThreadLog, message: Message| {
        let entry = aj_session::LogEntryKind::Message {
            message: AgentMessage::wire(message),
        };
        let appended = log.append(aj_agent::events::AgentId::Main, entry);
        appended.unwrap().id
    };
    let mut prompts = Vec::new();
    for turn in 0..TURNS {
        let id = format!("call-{turn}");
        let mut call = finalized_text_message("");
        call.content = vec![AssistantContent::ToolCall(ToolCall {
            is_raw: false,
            id: id.clone(),
            name: "read".into(),
            arguments: serde_json::json!({}),
        })];
        let prompt = Message::User(UserMessage::text(format!("prompt {turn}")));
        prompts.push(add(&mut log, prompt));
        add(&mut log, Message::Assistant(call));
        let output = ToolResultMessage::text(id, "read", format!("output {turn}"), false);
        add(&mut log, Message::ToolResult(output));
        if turn == 250 {
            let (kept, retained) = (prompts[100].clone(), vec![prompts[3].clone()]);
            let filter = aj_agent::events::AgentId::Main;
            let usage = Default::default();
            log.append_compaction(
                filter,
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
    }
    (log.session_id().to_string(), prompts)
}

/// Every reader that goes past the model context of the selected thread reads the rest: a
/// history page, a thread whose context reaches before the compaction, and
/// an export of the whole session.
#[tokio::test]
async fn readers_of_old_history_get_what_a_reopen_left_in_the_store() {
    let answer = vec![finalized_text_message("answer")];
    let (harness, provider) = goals::recorded(answer);
    let (session, prompts) = compacted_long_ago(&harness.persistence);
    {
        let log = ThreadLog::resume(&harness.persistence, &session).unwrap();
        let start = log.history(AgentId::Main).unwrap().window_start();
        assert_eq!(start, 301, "the fixture leaves turns 0 to 99 in the store");
    }

    // Paging back to the start shows an old call with its output.
    let mut client = Client::attach(&harness.host, &session).await;
    while client.chat.history_start(AgentId::Main) > 1 {
        let before = client.chat.history_start(AgentId::Main);
        let page = harness.host.history(&session, AgentId::Main, before, 200);
        assert!(
            client
                .client
                .apply_history(&mut client.chat, page.await.unwrap())
        );
    }
    let shown = main_tool_content(&client.canonical(), "call-5").to_string();
    assert!(shown.contains("output 5"), "{shown}");

    let source = branch_address(&harness.host, &session).await;

    // A thread off turn 20 has no compaction behind it, so its context is
    // every turn up to there, outputs included. It is named as a reader
    // does, by the prompt it replaces. The output before that prompt is
    // before the selected thread's model context.
    let fork = fork_with_prompt(
        &harness.host,
        &source,
        ForkPoint::Before(prompts[21].clone()),
        Default::default(),
        "create alternative",
    )
    .await;
    let mut client = Client::attach_branch(&harness.host, &fork).await;
    branch_prompt(&harness.host, &fork, "next").await;
    client.pump_until_idle().await;
    let contexts = provider.contexts.lock().unwrap().clone();
    let results: Vec<String> = contexts
        .last()
        .expect("a request")
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::ToolResult(result) => Some(format!("{:?}", result.content)),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 21, "turns 0 to 20");
    assert!(results[5].contains("output 5"), "{}", results[5]);

    // A thread that starts between a tool call and its output: the call is
    // answered as interrupted, and the agent's context holds that answer
    // after everything the store holds before it.
    let output = {
        let handles = harness.host.local_handles(&session).await.unwrap();
        let all = handles.log.lock().await.all();
        let entries = all.entries_in_order().into_iter();
        let found = entries.into_iter().find(|entry| match &entry.entry {
            aj_session::LogEntryKind::Message { message } => matches!(
                message.as_stored_wire(),
                Some(Message::ToolResult(result)) if result.tool_call_id == "call-30"
            ),
            _ => false,
        });
        found.expect("the output of turn 30").id.clone()
    };
    let interrupted = fork_with_prompt(
        &harness.host,
        &source,
        ForkPoint::Before(output),
        Default::default(),
        "create alternative",
    )
    .await;
    let mut client = Client::attach_branch(&harness.host, &interrupted).await;
    branch_prompt(&harness.host, &interrupted, "again").await;
    client.pump_until_idle().await;
    let contexts = provider.contexts.lock().unwrap().clone();
    let results: Vec<String> = contexts
        .last()
        .expect("a request")
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::ToolResult(result) => Some(format!("{:?}", result.content)),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 31, "turns 0 to 29 and the answer");
    assert!(results[29].contains("output 29"), "{}", results[29]);
    assert!(
        results[30].contains("interrupted before this tool call completed"),
        "{}",
        results[30]
    );

    // The export is the whole session, the other thread's old turns too.
    let html = harness.host.export_html(&session).await.unwrap().html;
    let (_, island) = html.split_once("id=\"session-data\">").unwrap();
    let (island, _) = island.split_once("</script>").unwrap();
    let standard = base64::engine::general_purpose::STANDARD;
    let gzipped = base64::Engine::decode(&standard, island.trim()).unwrap();
    let mut exported = String::new();
    let mut decoder = flate2::read::GzDecoder::new(&gzipped[..]);
    std::io::Read::read_to_string(&mut decoder, &mut exported).unwrap();
    assert!(exported.contains("output 50") && exported.contains("output 299"));
    harness.host.shutdown().await;
}

/// A compaction chooses the user's messages to keep among all of the
/// thread's. Of a reopened session that includes the ones from before its
/// model context, which the earlier compaction did not keep.
#[tokio::test]
async fn a_compaction_of_a_reopened_session_keeps_messages_from_before_its_context() {
    let summary = vec![finalized_text_message("CHECKPOINT")];
    let (harness, _provider) = goals::recorded(summary);
    let (session, prompts) = compacted_long_ago(&harness.persistence);
    // Room for the prompts of more turns than the model context holds,
    // and for less than the model context.
    harness.config.lock().unwrap().compact_keep_recent = 1400;
    let mut client = Client::attach(&harness.host, &session).await;
    harness
        .host
        .command(&session, Command::Compact { instructions: None })
        .await
        .expect("compact accepted");
    client.pump_until_idle().await;

    let handles = harness.host.local_handles(&session).await.unwrap();
    let all = handles.log.lock().await.all();
    let entries = all.entries_in_order().into_iter();
    let kept = entries.rev().find_map(|entry| match &entry.entry {
        aj_session::LogEntryKind::Compaction {
            summary,
            retained_user_entry_ids,
            ..
        } if summary.contains("CHECKPOINT") => Some(retained_user_entry_ids.clone()),
        _ => None,
    });
    let kept = kept.expect("the compaction was stored");
    // The model context starts at turn 100, and of the turns before it
    // the fixture's compaction kept the prompt of turn 3 alone. The
    // newest prompts are chosen first.
    for turn in [90, 99] {
        assert!(kept.contains(&prompts[turn]), "the prompt of turn {turn}");
    }
    harness.host.shutdown().await;
}

/// The queue a restart restores is the queue as the session left it:
/// steering is saved like a follow-up and a withdrawn message stays
/// withdrawn. What was queued on a thread holds the head there until it is
/// delivered or withdrawn. A restored message starts no turn, and the next
/// prompt delivers it once.
#[tokio::test]
async fn a_restart_restores_the_queue_as_the_session_left_it() {
    let slow = || {
        let answer = vec![finalized_text_message("slow enough to queue behind")];
        Harness::with_provider(scripted(answer, 1, Duration::from_millis(30)))
    };
    let steer = |text: &str| Command::Steer {
        agent: AgentId::Main,
        text: text.to_string(),
    };
    let queued = |harness: Harness, session: String| async move {
        let handles = harness.host.local_handles(&session).await.unwrap();
        let snapshot = (
            queued_kind(&handles.journal, AgentId::Main),
            queued_text(&handles.journal, AgentId::Main),
        );
        drop(handles);
        (harness, snapshot.0, snapshot.1)
    };

    // Steering queued behind a busy turn comes back as steering.
    let harness = slow();
    let session = harness.create().await;
    harness.prompt(&session, "first").await;
    let steered = harness.host.command(&session, steer("steer me")).await;
    steered.expect("steering queues behind the turn");
    harness.host.shutdown().await;
    let revived = harness.revive(vec![finalized_text_message("unused")]);
    let (revived, kind, text) = queued(revived, session.clone()).await;
    assert_eq!(
        (kind, text.as_str()),
        (Some(aj_agent::queue::PendingKind::Steering), "steer me")
    );

    // Opening another thread never moves or consumes the original queue.
    let source = branch_address(&revived.host, &session).await;
    let handles = revived
        .host
        .thread_local_handles(source.thread)
        .await
        .unwrap();
    let root = handles
        .log
        .lock()
        .await
        .system_prompt_id()
        .cloned()
        .unwrap();
    let fork = fork_with_prompt(
        &revived.host,
        &source,
        ForkPoint::Entry(root),
        Default::default(),
        "create alternative",
    )
    .await;
    let other = revived
        .host
        .thread_local_handles(fork.thread)
        .await
        .unwrap();
    assert!(other.journal.all_waiting().is_empty());
    assert_eq!(
        queued_kind(&handles.journal, AgentId::Main),
        Some(aj_agent::queue::PendingKind::Steering)
    );
    assert_eq!(queued_text(&handles.journal, AgentId::Main), "steer me");
    revived.host.shutdown().await;
    let again = revived.revive(vec![finalized_text_message("steered")]);
    let original = again
        .host
        .thread_local_handles(source.thread)
        .await
        .unwrap();
    assert_eq!(
        queued_kind(&original.journal, AgentId::Main),
        Some(aj_agent::queue::PendingKind::Steering)
    );
    assert_eq!(queued_text(&original.journal, AgentId::Main), "steer me");
    assert!(
        again
            .host
            .thread_local_handles(fork.thread)
            .await
            .unwrap()
            .journal
            .all_waiting()
            .is_empty()
    );
    let mut client = Client::attach_branch(&again.host, &source).await;
    again
        .host
        .thread_command(source.thread, Command::Continue)
        .await
        .expect("continue owner");
    client.pump_until_idle().await;
    assert_eq!(queued_kind(&original.journal, AgentId::Main), None);
    again.host.shutdown().await;

    // A follow-up queued behind a busy turn waits in the restored queue
    // without starting a turn. An agent has one pending message, so the
    // prompt that starts the next turn joins it: the two are one message,
    // the restored text first, delivered once.
    let prompts = |harness: &Harness| {
        let mut history = Vec::new();
        aj_session::prompt_history::recent_history_streaming(
            &harness.persistence,
            false,
            10,
            &|| false,
            &mut |p| history = p,
        )
        .unwrap();
        let texts = history.into_iter().rev();
        texts.map(|prompt| prompt.entry.text).collect::<Vec<_>>()
    };
    let harness = slow();
    let session = harness.create().await;
    harness.prompt(&session, "first").await;
    harness.prompt(&session, "queued").await;
    harness.host.shutdown().await;
    assert_eq!(prompts(&harness), ["first"], "the turn never reached it");
    let revived = harness.revive(vec![finalized_text_message("second answer")]);
    let mut client = Client::attach(&revived.host, &session).await;
    let (revived, _, text) = queued(revived, session.clone()).await;
    assert_eq!(text, "queued");
    assert_eq!(prompts(&revived), ["first"], "restoring starts no turn");
    revived.prompt(&session, "second").await;
    tokio::time::timeout(Duration::from_secs(10), async {
        while prompts(&revived).len() < 2 {
            client.pump_until_idle().await;
        }
    })
    .await
    .expect("the next turn delivers the restored message with its prompt");
    client.pump_until_idle().await;
    assert_eq!(prompts(&revived), ["first", "queued\nsecond"]);
    revived.host.shutdown().await;
    let again = revived.revive(Vec::new());
    let (again, _, text) = queued(again, session).await;
    assert!(text.is_empty(), "the message was delivered: {text:?}");
    assert_eq!(prompts(&again), ["first", "queued\nsecond"]);
    again.host.shutdown().await;

    // A message withdrawn from the queue does not come back either.
    let harness = slow();
    let session = harness.create().await;
    harness.prompt(&session, "first").await;
    harness.prompt(&session, "changed my mind").await;
    let remove = Command::Queue(QueueOp::Remove {
        agent: AgentId::Main,
    });
    let withdrawn = harness.host.command(&session, remove).await.unwrap();
    assert!(matches!(withdrawn, CommandOutcome::Withdrawn(Some(_))));
    harness.host.shutdown().await;
    let revived = harness.revive(Vec::new());
    let (revived, kind, _) = queued(revived, session).await;
    assert_eq!(kind, None, "the withdrawn message stayed withdrawn");
    revived.host.shutdown().await;
}

/// Accepting or withdrawing queued input commits before taking effect.
/// A refused write leaves the queue unchanged, including after a restart.
#[tokio::test]
async fn a_queue_change_that_cannot_be_saved_is_refused_and_changes_nothing() {
    let answer = vec![finalized_text_message("slow enough to queue behind")];
    let harness = Harness::with_provider(scripted(answer, 1, Duration::from_millis(30)));
    let session = harness.create().await;
    harness.prompt(&session, "first").await;
    harness.prompt(&session, "queued").await;
    let handles = harness.host.local_handles(&session).await.unwrap();
    let queued = || queued_text(&handles.journal, AgentId::Main);

    harness.persistence.refuse_sqlite_pending_writes();
    let refused = harness.host.command(&session, prompt("more")).await;
    let said = refused.expect_err("the save was refused").to_string();
    assert!(
        said.contains("the queued message could not be saved"),
        "{said}"
    );
    assert_eq!(queued(), "queued", "the refused text was not queued");
    let remove = Command::Queue(QueueOp::Remove {
        agent: AgentId::Main,
    });
    let refused = harness.host.command(&session, remove).await;
    assert!(refused.is_err(), "{refused:?}");
    assert_eq!(queued(), "queued", "the message is still queued");
    drop(handles);
    harness.host.shutdown().await;

    // A restart agrees with what the commands answered.
    let revived = harness.revive(Vec::new());
    let handles = revived.host.local_handles(&session).await.unwrap();
    assert_eq!(queued_text(&handles.journal, AgentId::Main), "queued");
    drop(handles);
    revived.host.shutdown().await;
}

/// A settings change is recorded before it is staged, so one the session
/// cannot record is refused and the next turn runs on the old setting.
#[tokio::test]
async fn a_setting_that_cannot_be_recorded_is_not_applied() {
    let harness = Harness::new(vec![finalized_text_message("done")]);
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "first").await;
    client.pump_until_idle().await;
    let handles = harness.host.local_handles(&session).await.unwrap();
    let thinking = || handles.run_config.lock().unwrap().main.thinking.clone();
    let before = thinking();
    assert_ne!(before, Some(aj_models::ThinkingConfig::High));

    fail_sqlite_commits(&mut *handles.log.lock().await);
    let change = Command::Settings(SettingsChange {
        agent: AgentId::Main,
        persist: PersistAction::None,
        axis: SettingsAxis::Thinking(Some(aj_models::ThinkingConfig::High)),
    });
    let refused = harness.host.command(&session, change).await;
    let said = refused.expect_err("the change was refused").to_string();
    assert!(said.contains("not changed"), "{said}");
    assert_eq!(thinking(), before);
}

/// Whether a fresh attach opens on an interrupted turn, and whether the
/// client it is folded into shows the notice.
async fn opens_interrupted(harness: &Harness, session: &str) -> (bool, bool) {
    let address = branch_address(&harness.host, session).await;
    opens_interrupted_branch(harness, &address).await
}

async fn opens_interrupted_branch(harness: &Harness, address: &ThreadAddress) -> (bool, bool) {
    let mut client = Client::attach_branch(&harness.host, address).await;
    let handles = harness
        .host
        .thread_local_handles(address.thread)
        .await
        .unwrap();
    let turn = handles.journal.turn(AgentId::Main);
    let stored = turn == aj_session::TurnState::Interrupted;
    drop(handles);
    client.drain_into_fold();
    let transcript = client.chat.transcript(AgentId::Main).expect("main");
    let shown = transcript.entries().iter().any(|entry| {
        matches!(&entry.kind, aj_app::chat::EntryKind::Notice(notice)
            if notice.text.contains("The last turn did not finish"))
    });
    (stored, shown)
}

/// A turn is interrupted when its process ended before it did. One that
/// was cancelled, or that a later turn followed, is not.
#[tokio::test]
async fn only_a_turn_its_process_abandoned_reopens_interrupted() {
    let slow = || {
        let answer = vec![finalized_text_message("slow enough to be cut short")];
        Harness::with_provider(scripted(answer, 1, Duration::from_millis(30)))
    };

    // The host stops while the turn runs.
    let harness = slow();
    let session = harness.create().await;
    harness.prompt(&session, "first").await;
    harness.host.shutdown().await;
    let revived = harness.revive(vec![finalized_text_message("answered")]);
    assert_eq!(opens_interrupted(&revived, &session).await, (true, true));
    // It stays so across another restart, until a turn runs.
    revived.host.shutdown().await;
    let revived = revived.revive(vec![finalized_text_message("answered")]);
    assert_eq!(opens_interrupted(&revived, &session).await, (true, true));
    let mut client = Client::attach(&revived.host, &session).await;
    revived
        .host
        .command(&session, Command::Continue)
        .await
        .unwrap();
    client.pump_until_idle().await;
    revived.host.shutdown().await;
    let revived = revived.revive(Vec::new());
    assert_eq!(opens_interrupted(&revived, &session).await, (false, false));
    revived.host.shutdown().await;

    // The user cancels the turn, then the host stops.
    let harness = slow();
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "first").await;
    let cancel = Command::Cancel {
        agent: AgentId::Main,
    };
    harness.host.command(&session, cancel).await.unwrap();
    client.pump_until_idle().await;
    harness.host.shutdown().await;
    let revived = harness.revive(Vec::new());
    assert_eq!(opens_interrupted(&revived, &session).await, (false, false));
    revived.host.shutdown().await;
}

/// An interrupted turn stays with its owner when another thread is opened.
#[tokio::test]
async fn an_interrupted_turn_belongs_to_its_branch() {
    let answer = vec![finalized_text_message("slow enough to be cut short")];
    let harness = Harness::with_provider(scripted(answer, 1, Duration::from_millis(30)));
    let session = harness.create().await;
    harness.prompt(&session, "first").await;
    harness.host.shutdown().await;
    let revived = harness.revive(Vec::new());
    assert_eq!(opens_interrupted(&revived, &session).await, (true, true));

    let (root, tip) = {
        let handles = revived.host.local_handles(&session).await.unwrap();
        let log = handles.log.lock().await;
        let root = log.system_prompt_id().cloned().expect("a root");
        (root, log.head().cloned().expect("a head"))
    };
    let source = branch_address(&revived.host, &session).await;
    let fork = fork_with_prompt(
        &revived.host,
        &source,
        ForkPoint::Entry(root),
        Default::default(),
        "create alternative",
    )
    .await;
    assert_eq!(
        opens_interrupted_branch(&revived, &fork).await,
        (false, false)
    );
    assert_eq!(
        opens_interrupted_branch(&revived, &source).await,
        (true, true)
    );
    assert_eq!(
        revived
            .host
            .thread_local_handles(source.thread)
            .await
            .unwrap()
            .journal
            .lock()
            .await
            .head(),
        Some(&tip)
    );
    revived.host.shutdown().await;
}

#[tokio::test]
async fn navigation_refuses_legacy_files_until_explicit_migration() {
    let mut h = Harness::new(vec![finalized_text_message("answer")]);
    let session = h
        .host
        .create_with(None, None, Some("legacy name".into()), None)
        .await
        .unwrap();
    let mut client = Client::attach(&h.host, &session).await;
    h.prompt(&session, "legacy prompt").await;
    client.pump_until_idle().await;
    h.host.shutdown().await;
    let file = h.demote_to_jsonl(&session);
    let bytes = std::fs::read(&file).unwrap();
    let cold = h.revive(Vec::new());
    assert!(!cold.persistence.in_database(&session).unwrap());
    assert!(matches!(
        cold.host
            .open_target(&session, Some(aj_session::ThreadId::from_u128(99)))
            .await,
        Err(HostError::UnknownSession(_))
    ));
    assert!(matches!(
        cold.host.open_target(&session, None).await,
        Err(HostError::UnknownSession(_))
    ));
    assert!(!cold.persistence.in_database(&session).unwrap());
    cold.persistence.migrate_jsonl(&session).unwrap();
    let thread = cold
        .host
        .open_target(&session, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        cold.persistence.thread_summaries(&session).unwrap()[0].id,
        thread
    );
    let row = summary(&cold.host, &session).await.unwrap();
    assert!(!row.live);
    assert_eq!(row.tag.as_deref(), Some("legacy name"));
    assert_eq!(std::fs::read(file).unwrap(), bytes);
    cold.host.shutdown().await;
}

#[tokio::test]
async fn an_empty_file_is_not_a_draft() {
    let h = Harness::new(Vec::new());
    let session = "20261210-120000";
    let file = h
        .persistence
        .sessions_dir()
        .join(format!("{session}.jsonl"));
    std::fs::create_dir_all(h.persistence.sessions_dir()).unwrap();
    std::fs::write(&file, "").unwrap();
    assert!(matches!(
        h.host.open_target(session, None).await,
        Err(HostError::UnknownSession(_))
    ));
    assert!(!h.persistence.in_database(session).unwrap());
    assert!(summary(&h.host, session).await.is_none());
    assert!(std::fs::read(file).unwrap().is_empty());
    h.host.shutdown().await;
}
