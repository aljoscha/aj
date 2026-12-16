//! Catch-up equivalence for the client fold: a client that attaches late,
//! or loses its connection mid-turn and re-attaches, has to converge on
//! the same state as one that watched the whole turn.
//!
//! The turn is a real scripted-provider run. What a watching client is
//! given is what the session's journal published: each commit's entries,
//! and what the agent announced beside them. What an attaching client is
//! given is a real block, read from the store for the position it offers.
//! The fold under test is the real [`SessionClient`], which derives what it
//! shows from the entries either way.
//!
//! What makes this converge is that a client is given each entry once, by
//! position: a block carries the entries after the position the client
//! offers, or starts the client afresh, and a commit that is both in a
//! block and queued behind it is filtered by the host. The model does not
//! make a second showing of an entry harmless, and nothing here relies on
//! it.

use aj_agent::events::{AgentEvent, AgentId, AgentSettings};
use aj_app::chat::{ChatState, EntryKind, SubAgentStatus, ToolStatus};
use aj_app::test_support::{
    CanonicalEntry, CanonicalState, FIXTURE_EPOCH, HostState, View, assert_canonical_eq,
    assert_convergent_eq, assert_no_dangling, build_tagged_test_agent, finalized_text_message,
    scripted_run_config,
};
use aj_models::types::{AssistantContent, AssistantError, ErrorCategory, StopReason, ToolCall};
use aj_session::{Committed, ProjectSessions, ThreadRead};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

/// The epoch the host serves under. One materialization means one epoch,
/// which the client adopts on its first attach and keeps across every
/// re-attach.
const EPOCH: &str = FIXTURE_EPOCH;

/// A client that attached the session as soon as it was created. The
/// store holds nothing of the session yet, so the block starts afresh
/// and carries no entry: the turn's first commit creates the session
/// and publishes its creation entries (its context notice) too.
fn attached(seeded: &ThreadRead) -> View {
    let mut client = unattached();
    reattach(&mut client, seeded, EPOCH);
    client
}

/// A client that has attached nothing yet.
fn unattached() -> View {
    View::new(aj_agent::events::AgentSettings {
        context_window: 200_000,
        ..scripted_settings()
    })
}

/// Apply the attach block a host that runs nothing serves under `epoch`
/// for the cursor `client` offers. The block's opening `state` carries
/// the `working` seed, which no entry can carry: a bracket whose
/// `AgentEnd` fell into the disconnected window would otherwise leave a
/// spinner running forever.
fn reattach(client: &mut View, read: &ThreadRead, epoch: &str) {
    client.attach(read, epoch, &HostState::default());
}

/// The two cumulative-snapshot events, the lossy frame class.
fn is_lossy(item: &Committed) -> bool {
    matches!(
        item,
        Committed::Event {
            event: AgentEvent::MessageUpdate { .. } | AgentEvent::ToolExecutionUpdate { .. },
            ..
        } | Committed::ThreadEvent {
            event: AgentEvent::MessageUpdate { .. } | AgentEvent::ToolExecutionUpdate { .. },
            ..
        }
    )
}

fn scripted_settings() -> AgentSettings {
    AgentSettings {
        context_window: 0,
        provider: "scripted".into(),
        model_id: "scripted".into(),
        thinking: "off".into(),
        thinking_display: "default".into(),
        speed: "standard".into(),
        verbosity: "default".into(),
    }
}

/// One scripted turn as a client would have seen it: the read of the
/// session as it was created (what the first attach block serves), what
/// the journal published during the turn, and the read of the finished
/// session.
struct Recorded {
    _dir: TempDir,
    seeded: ThreadRead,
    frames: Vec<Committed>,
    log: ThreadRead,
}

async fn scripted_tool_turn() -> Recorded {
    let mut calling = finalized_text_message("let me check");
    calling.content.push(AssistantContent::ToolCall(ToolCall {
        is_raw: false,
        id: "call-1".into(),
        name: "bash".into(),
        arguments: serde_json::json!({"command": "true", "description": "check"}),
    }));
    calling.stop_reason = StopReason::ToolUse;
    let run = recorded_turn(
        vec![calling, finalized_text_message("nothing there")],
        "check",
    )
    .await;
    let client = uninterrupted(&run);
    assert_completed_turn(&client.chat, "check", "nothing there");
    let entries = client
        .chat
        .transcript(AgentId::Main)
        .expect("main transcript")
        .entries();
    let tools: Vec<_> = entries
        .iter()
        .filter_map(|entry| match &entry.kind {
            EntryKind::Tool(tool) => Some((tool.tool.as_str(), tool.status)),
            _ => None,
        })
        .collect();
    assert_eq!(
        tools,
        [("bash", ToolStatus::Done { is_error: false })],
        "the tool completed once"
    );
    run
}

/// Drive one scripted turn that spawns a blocking sub-agent, and return
/// its tagged live frames plus the log.
///
/// The parent and the sub-agent share one scripted provider, so the
/// scripts are consumed in run order across both: the parent's `agent`
/// tool call, the sub-agent's single-turn report, then the parent's
/// concluding text.
async fn scripted_sub_agent_turn() -> Recorded {
    let mut spawning = finalized_text_message("delegating that");
    spawning.content.push(AssistantContent::ToolCall(ToolCall {
        is_raw: false,
        id: "call-sub".into(),
        name: "agent".into(),
        arguments: serde_json::json!({"task": "look into it"}),
    }));
    spawning.stop_reason = StopReason::ToolUse;
    let run = recorded_turn(
        vec![
            spawning,
            finalized_text_message("the sub found nothing"),
            finalized_text_message("nothing to report"),
        ],
        "delegate the search",
    )
    .await;
    let reference = uninterrupted(&run);
    assert_completed_turn(&reference.chat, "delegate the search", "nothing to report");
    let main = reference
        .chat
        .transcript(AgentId::Main)
        .expect("main transcript");
    assert!(
        main.entries().iter().any(|entry| matches!(
            &entry.kind, EntryKind::SubAgent(sub)
                if sub.status == SubAgentStatus::Done
                    && sub.report.as_deref() == Some("the sub found nothing")
        )),
        "the parent shows the completed sub-agent's report"
    );
    let sub = reference
        .chat
        .transcript(AgentId::Sub(1))
        .expect("sub transcript");
    assert!(
        sub.entries().iter().any(|entry| matches!(
            &entry.kind, EntryKind::Assistant(assistant)
                if assistant.finalized && assistant.message.content.iter().any(|content| matches!(
                    content, AssistantContent::Text(text) if text.text == "the sub found nothing"
                ))
        )),
        "the sub-agent has its own completed answer"
    );
    run
}

/// Drive one scripted turn whose first inference fails transiently and is
/// retried into a success, and return its tagged live frames plus the log.
///
/// Both attempts are persisted: the agent brackets each inference with a
/// `MessageStart`/`MessageEnd` pair, so the failed partial lands on disk
/// even though it never reaches the transcript. Only the successful one
/// reports usage.
async fn scripted_retried_turn() -> Recorded {
    let mut failed = finalized_text_message("");
    failed.stop_reason = StopReason::Error;
    failed.error = Some(AssistantError::new(
        ErrorCategory::Transient,
        "stream ended without a terminal event",
    ));
    let mut recovered = finalized_text_message("recovered");
    // Real usage on the attempt that completed, so the surviving
    // `UsageUpdate` is one carrying tokens rather than an empty default.
    recovered.usage.input = 40;
    recovered.usage.output = 7;
    recovered.usage.total_tokens = 47;
    recorded_turn(vec![failed, recovered], "try that").await
}

/// Drive one scripted turn that spawns a blocking sub-agent and is
/// cancelled while the sub-agent waits for its first response. The cancel
/// reaches the sub-agent, which stores its aborted response and ends.
///
/// The run's end is stored before the agent reports its own turn ended,
/// so the run's box closes from that entry on every client.
async fn scripted_cancelled_sub_agent_turn() -> Recorded {
    let mut spawning = finalized_text_message("delegating that");
    spawning.content.push(AssistantContent::ToolCall(ToolCall {
        is_raw: false,
        id: "call-sub".into(),
        name: "agent".into(),
        arguments: serde_json::json!({"task": "look into it"}),
    }));
    spawning.stop_reason = StopReason::ToolUse;
    let cancel_at = |event: &AgentEvent| {
        matches!(
            event,
            AgentEvent::MessageStart {
                agent_id: AgentId::Sub(1),
                ..
            }
        )
    };
    let run = recorded(
        vec![spawning, finalized_text_message("never delivered")],
        "delegate the search",
        Some(Box::new(cancel_at)),
    )
    .await;

    let reference = uninterrupted(&run);
    let main = reference
        .chat
        .transcript(AgentId::Main)
        .expect("main transcript");
    let boxes: Vec<_> = main
        .entries()
        .iter()
        .filter_map(|entry| match &entry.kind {
            EntryKind::SubAgent(sub) => Some((sub.status, sub.report.is_some())),
            _ => None,
        })
        .collect();
    assert_eq!(
        boxes,
        [(SubAgentStatus::Failed, true)],
        "the watcher shows the cancelled run as failed, with its end record's report"
    );
    let sub = reference.chat.transcript(AgentId::Sub(1));
    let responses: Vec<_> = sub
        .iter()
        .flat_map(|sub| sub.entries())
        .filter_map(|entry| match &entry.kind {
            EntryKind::Assistant(assistant) => Some(assistant.message.stop_reason.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        responses,
        [StopReason::Aborted],
        "the run was cancelled before its first response"
    );
    run
}

/// Drive `prompt` against a scripted agent replaying `messages`, and
/// return the tagged frames it emitted plus the resulting log.
async fn recorded_turn(
    messages: Vec<aj_models::types::AssistantMessage>,
    prompt: &str,
) -> Recorded {
    recorded(messages, prompt, None).await
}

/// [`recorded_turn`], cancelling the turn once the agent has announced an
/// event `cancel_at` accepts and waits for something: the cancel lands
/// from outside the turn, as a host's does, while the work the event
/// started is pending. Without `cancel_at` the turn has to complete, and
/// with it the turn has to end as cancelled.
async fn recorded(
    messages: Vec<aj_models::types::AssistantMessage>,
    prompt: &str,
    cancel_at: Option<Box<dyn Fn(&AgentEvent) -> bool + Send + Sync>>,
) -> Recorded {
    let dir = TempDir::new().expect("tempdir");
    let persistence = ProjectSessions::new(dir.path().to_path_buf());
    let run_config = scripted_run_config(messages);
    let (mut agent, log, _handle, mut frames) = build_tagged_test_agent(&persistence, &run_config);
    let seeded = log.lock().await.client_read();

    let cancel = CancellationToken::new();
    let cancelling = cancel_at.is_some();
    let reached = std::sync::Arc::new(tokio::sync::Notify::new());
    let _subscription = cancel_at.map(|cancel_at| {
        let reached = std::sync::Arc::clone(&reached);
        agent.subscribe(std::sync::Arc::new(move |event| {
            if cancel_at(event) {
                reached.notify_one();
            }
            Box::pin(async {})
        }))
    });
    let turn = agent.prompt(prompt.to_string(), cancel.clone());
    let outcome = if cancelling {
        // Polled after the turn, every time and in the same task: the
        // cancel fires as soon as the turn has to wait for something.
        let cancelled = async {
            reached.notified().await;
            cancel.cancel();
        };
        tokio::join!(biased; turn, cancelled).0
    } else {
        turn.await
    };
    match outcome {
        Err(aj_agent::TurnError::Aborted) if cancelling => {}
        outcome => {
            assert!(!cancelling, "the turn was not cancelled: {outcome:?}");
            outcome.expect("scripted turn");
        }
    }

    let mut recorded = Vec::new();
    while let Ok(item) = frames.try_recv() {
        recorded.push(item);
    }
    let finished = log.lock().await.client_read();
    Recorded {
        _dir: dir,
        seeded,
        frames: recorded,
        log: finished,
    }
}

/// Fold every frame with no interruption: the reference state.
fn uninterrupted(run: &Recorded) -> View {
    let mut client = attached(&run.seeded);
    for frame in &run.frames {
        client.stream(frame.clone());
    }
    client
}

/// The comparison needs a completed turn, not two equally empty folds.
/// Check the user-visible fixture content independently of the projection.
fn assert_completed_turn(chat: &ChatState, prompt: &str, answer: &str) {
    let entries = chat
        .transcript(AgentId::Main)
        .expect("main transcript")
        .entries();
    let prompts: Vec<_> = entries
        .iter()
        .filter_map(|entry| match &entry.kind {
            EntryKind::User(user) => Some(user.joined_text()),
            _ => None,
        })
        .collect();
    assert_eq!(prompts, [prompt], "the prompt appears once");
    assert!(
        entries.iter().any(|entry| matches!(
            &entry.kind, EntryKind::Assistant(assistant)
                if assistant.finalized && assistant.message.content.iter().any(|content| matches!(
                    content, AssistantContent::Text(text) if text.text == answer
                ))
        )),
        "the concluding answer reached the transcript"
    );
    assert_eq!(
        entries
            .iter()
            .filter(|entry| matches!(entry.kind, EntryKind::RoundUsage(_)))
            .count(),
        2,
        "both successful inferences report usage, including zero-token usage"
    );
}

/// The sweep: for every pair `(cut, resume)` simulate a disconnect after
/// `cut` frames and a re-attach that resumes live delivery at `resume`,
/// losing everything in between, and require the same canonical state as
/// the uninterrupted fold.
fn sweep(run: &Recorded, expected: &CanonicalState) {
    let Recorded {
        seeded,
        frames,
        log,
        ..
    } = run;
    for cut in 0..=frames.len() {
        for resume in cut..=frames.len() {
            let mut client = attached(seeded);
            for frame in &frames[..cut] {
                client.stream(frame.clone());
            }
            reattach(&mut client, log, EPOCH);
            for frame in &frames[resume..] {
                // The server drops the lossy frames that were in flight
                // when an attach was served, because a
                // cumulative snapshot delivered after the durable frame
                // that superseded it resurrects stale transient state: a
                // `MessageUpdate` for a message the backfill already
                // finalized would paint a second, unfinalized copy of it.
                // This block is read from the finished session, so it
                // supersedes every snapshot left in the stream.
                if is_lossy(frame) {
                    continue;
                }
                client.stream(frame.clone());
            }
            assert_canonical_eq(
                &client.canonical(),
                expected,
                &format!("cut {cut}, resume {resume}"),
            );
            assert_no_dangling(&client.chat);
        }
    }
}

#[tokio::test]
async fn every_cut_and_resume_of_a_tool_turn_converges() {
    let run = scripted_tool_turn().await;
    let reference = uninterrupted(&run);
    let expected = reference.canonical();
    assert_no_dangling(&reference.chat);

    sweep(&run, &expected);
}

#[tokio::test]
async fn every_cut_and_resume_of_a_sub_agent_turn_converges() {
    let run = scripted_sub_agent_turn().await;
    let reference = uninterrupted(&run);
    let expected = reference.canonical();
    assert_no_dangling(&reference.chat);

    sweep(&run, &expected);
}

/// A cancel of the parent's turn drops the sub-agent's run. The run's end
/// is an entry, so a client that lost any part of the turn shows the box
/// as the one that watched does.
#[tokio::test]
async fn every_cut_and_resume_of_a_cancelled_sub_agent_turn_converges() {
    let run = scripted_cancelled_sub_agent_turn().await;
    let reference = uninterrupted(&run);
    let expected = reference.canonical();
    assert_no_dangling(&reference.chat);

    sweep(&run, &expected);
}

/// A host restart mints a fresh epoch, so the cursor the client offers is
/// stale and the whole log comes back under the new epoch. The client
/// drops everything it built under the old epoch and rebuilds from the
/// full backfill, which has to land on the same state.
#[tokio::test]
async fn an_attach_under_a_new_epoch_rebuilds_the_same_state() {
    for run in [scripted_tool_turn().await, scripted_sub_agent_turn().await] {
        let mut client = uninterrupted(&run);
        let expected = client.canonical();
        reattach(&mut client, &run.log, "epoch-2");

        assert_canonical_eq(
            &client.canonical(),
            &expected,
            "full backfill under a new epoch",
        );
        assert_no_dangling(&client.chat);
        assert_eq!(
            client.client.cursor().map(|cursor| cursor.epoch),
            Some("epoch-2".to_string()),
            "the client offers the adopted epoch",
        );
    }
}

#[tokio::test]
async fn a_reattach_across_a_retried_inference_gains_no_usage_row() {
    let run = scripted_retried_turn().await;
    let log = &run.log;

    // The fixture only measures something if the failed attempt really was
    // persisted: that entry is what a projection can over-derive from.
    let stored = log.block(None).expect("read the session").entries.entries;
    let persisted_assistants = stored
        .iter()
        .filter(|placed| {
            matches!(
                placed.entry.entry,
                aj_session::LogEntryKind::Message { ref message }
                    if matches!(message.as_stored_wire(), Some(aj_models::types::Message::Assistant(_)))
            )
        })
        .count();
    assert_eq!(
        persisted_assistants, 2,
        "the log has to hold the failed attempt beside the recovery, or a \
         projection deriving usage per assistant message cannot go wrong here",
    );

    // The retry emits a "Retrying inference" notice with no durable origin,
    // which no backfill can hand over, so the tier for a client
    // that was disconnected is the convergent one. It masks that notice and
    // nothing else: usage rows stay under comparison, which is the point here.
    let expected = uninterrupted(&run).canonical().convergent();
    let mut rebuilt = attached(&run.seeded);
    reattach(&mut rebuilt, log, EPOCH);
    let rebuilt_state = rebuilt.canonical();

    // The harm is a usage row for an attempt that reported no usage, so name
    // the usage rows before comparing whole states: this says which message
    // each one is attached to, where the state comparison would only say that
    // two long values differ.
    let usage_rows = |state: &CanonicalState| -> Vec<Option<String>> {
        state
            .agent(AgentId::Main)
            .expect("main transcript")
            .entries
            .iter()
            .filter_map(|entry| match entry {
                CanonicalEntry::RoundUsage { source_entry, .. } => Some(source_entry.clone()),
                _ => None,
            })
            .collect()
    };
    let live_rows = usage_rows(&uninterrupted(&run).canonical());
    assert_eq!(
        live_rows.len(),
        1,
        "a retried turn reports usage once, for the attempt that completed",
    );
    assert_eq!(
        usage_rows(&rebuilt_state),
        live_rows,
        "a backfill across the retry derives one usage row, attached to the \
         message that reported it, and none for the attempt that failed",
    );

    assert_convergent_eq(
        &rebuilt_state.convergent(),
        &expected,
        "full backfill across a retried inference",
    );
    assert_no_dangling(&rebuilt.chat);
}

/// The tool turn of [`scripted_tool_turn`], with the read a host would
/// serve a client that attaches while the call runs, and the number of
/// frames published by then.
///
/// The read is planned when the call's start is taken off the stream. The
/// turn is not polled between the two, so the call cannot have finished.
async fn tool_turn_read_mid_call() -> (Recorded, usize, ThreadRead) {
    let mut calling = finalized_text_message("let me check");
    calling.content.push(AssistantContent::ToolCall(ToolCall {
        is_raw: false,
        id: "call-1".into(),
        name: "bash".into(),
        arguments: serde_json::json!({"command": "true", "description": "check"}),
    }));
    calling.stop_reason = StopReason::ToolUse;
    let dir = TempDir::new().expect("tempdir");
    let persistence = ProjectSessions::new(dir.path().to_path_buf());
    let run_config = scripted_run_config(vec![calling, finalized_text_message("nothing there")]);
    let (mut agent, log, _handle, mut frames) = build_tagged_test_agent(&persistence, &run_config);
    let seeded = log.lock().await.client_read();

    let mut recorded = Vec::new();
    let mut mid = None;
    {
        let turn = agent.prompt("check".to_string(), CancellationToken::new());
        tokio::pin!(turn);
        loop {
            tokio::select! {
                biased;
                item = frames.recv() => {
                    let item = item.expect("the journal's stream stays open");
                    let started = matches!(
                        &item,
                        Committed::Event { event: AgentEvent::ToolExecutionStart { .. }, .. }
                        | Committed::ThreadEvent { event: AgentEvent::ToolExecutionStart { .. }, .. }
                    );
                    recorded.push(item);
                    if started && mid.is_none() {
                        mid = Some((recorded.len(), log.lock().await.client_read()));
                    }
                }
                result = &mut turn => {
                    result.expect("scripted turn");
                    break;
                }
            }
        }
    }
    while let Ok(item) = frames.try_recv() {
        recorded.push(item);
    }
    let finished = log.lock().await.client_read();
    let (at, mid) = mid.expect("the call started");
    let run = Recorded {
        _dir: dir,
        seeded,
        frames: recorded,
        log: finished,
    };
    (run, at, mid)
}

/// A call's cell as a client shows it: where it sits in the main
/// transcript, its call id and its status.
fn tool_cells(chat: &ChatState) -> Vec<(usize, String, ToolStatus)> {
    let entries = chat.transcript(AgentId::Main).expect("main transcript");
    let cells = entries.entries().iter().enumerate();
    cells
        .filter_map(|(at, entry)| match &entry.kind {
            EntryKind::Tool(tool) => Some((at, tool.call_id.clone(), tool.status)),
            _ => None,
        })
        .collect()
}

/// A client that attaches while a call runs shows the call's cell, in the
/// place and under the identity a client that watched the turn shows it,
/// and the two go on to the same state.
#[tokio::test]
async fn a_client_that_attaches_while_a_call_runs_shows_its_cell() {
    let (run, at, mid) = tool_turn_read_mid_call().await;

    // The fixture measures something only if the block the late client is
    // given holds the call and not its result.
    let block = mid.block(None).expect("read the block").entries.entries;
    let stored = |wanted: fn(&aj_models::types::Message) -> bool| {
        block.iter().any(|placed| {
            matches!(
                &placed.entry.entry,
                aj_session::LogEntryKind::Message { message }
                    if message.as_stored_wire().is_some_and(wanted)
            )
        })
    };
    assert!(stored(|message| matches!(
        message,
        aj_models::types::Message::Assistant(response)
            if response.content.iter().any(|part| matches!(part, AssistantContent::ToolCall(_)))
    )));
    assert!(!stored(|message| matches!(
        message,
        aj_models::types::Message::ToolResult(_)
    )));

    let working = HostState {
        working: true,
        ..HostState::default()
    };
    let mut watching = attached(&run.seeded);
    // The host says the turn runs to the client that watches and to the
    // one that attaches.
    watching.host_says(EPOCH, &working);
    for frame in &run.frames[..at] {
        watching.stream(frame.clone());
    }
    let mut late = unattached();
    late.attach(&mid, EPOCH, &working);

    assert_eq!(
        tool_cells(&late.chat),
        [(4, "call-1".to_string(), ToolStatus::Running)],
        "the call shows as running, after the session's notice, the prompt, \
         the response that makes the call and its usage",
    );
    assert_convergent_eq(
        &late.canonical().convergent(),
        &watching.canonical().convergent(),
        "attached while the call runs",
    );

    for frame in &run.frames[at..] {
        watching.stream(frame.clone());
        late.stream(frame.clone());
    }
    watching.host_says(EPOCH, &HostState::default());
    late.host_says(EPOCH, &HostState::default());
    assert_eq!(
        tool_cells(&late.chat),
        [(
            4,
            "call-1".to_string(),
            ToolStatus::Done { is_error: false }
        )],
        "the result lands in the cell the call opened",
    );
    assert_convergent_eq(
        &late.canonical().convergent(),
        &watching.canonical().convergent(),
        "after the turn",
    );
    assert_canonical_eq(
        &watching.canonical(),
        &uninterrupted(&run).canonical(),
        "the watching client is the reference",
    );
    assert_no_dangling(&late.chat);
}
