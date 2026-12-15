//! A cancel of a turn that waits for a foreground sub-agent reaches the
//! sub-agent, which ends as any cancelled agent does: every open tool call
//! of its thread gets a result, its turn is stored as stopped and its run
//! gets its end record. Then the call that waited gets its cancelled
//! result. A turn that ends without running its cancel path leaves the
//! same for its host to store.
//!
//! The claims are about what the store holds, so they are asserted on the
//! stored entries of both threads, on the stored turn of each thread and
//! on the command's process.

use super::interruptions::{Inference, command, held, held_with_panic, next};
use super::recovery::stored_state;
use super::tasks::{eventually, gated};
use super::*;
use aj_agent::events::SubAgentConclusion;
use aj_models::types::{AssistantContent, Message, StopReason, ToolCall};
use aj_session::{LogEntry, LogEntryKind};
use aj_tools::testing::Reaper;
use tokio::sync::mpsc::UnboundedReceiver;

const CANCELLED_CALL: &str = "agent: cancelled by user";
const MAIN_CANCEL: Command = Command::Cancel {
    agent: AgentId::Main,
};

/// An assistant message that delegates one task per id of `calls`, all in
/// one batch.
fn delegating(calls: &[&str]) -> AssistantMessage {
    let task = serde_json::json!({"task": "look into it"});
    let mut message = calling("delegating", calls[0], "agent", task.clone());
    for call in &calls[1..] {
        message.content.push(AssistantContent::ToolCall(ToolCall {
            id: (*call).to_string(),
            name: "agent".into(),
            arguments: task.clone(),
            is_raw: false,
        }));
    }
    message
}

/// A foreground command that never ends by itself, as the assistant
/// message that runs it under `call`, and the file it writes its pid to.
fn endless(scratch: &TempDir, call: &str) -> (AssistantMessage, PathBuf) {
    let pid_file = scratch.path().join(format!("{call}.pid"));
    let command = format!(
        "echo $$ > '{}'; {}",
        pid_file.display(),
        gated(&scratch.path().join("never"))
    );
    let args = serde_json::json!({"command": command, "timeout": 300, "description": "run"});
    (calling("running it", call, "bash", args), pid_file)
}

/// The pid the command of [`endless`] wrote, once it runs, held so that
/// the command ends with the test.
pub(super) async fn running(pid_file: &std::path::Path) -> (u32, Reaper) {
    let pid = || std::fs::read_to_string(pid_file).ok()?.trim().parse().ok();
    eventually("the command to run", || pid().is_some()).await;
    let pid: u32 = pid().unwrap();
    assert!(process_running(pid), "the command runs");
    (pid, Reaper(pid))
}

pub(super) fn entries(harness: &Harness, session: &str) -> Vec<LogEntry> {
    let entries = harness.persistence.read_entries(session);
    entries.expect("read the stored session")
}

fn wire(entry: &LogEntry) -> Option<Message> {
    match &entry.entry {
        LogEntryKind::Message { message } => message.as_stored_wire().cloned(),
        _ => None,
    }
}

/// The ids of the tool calls on `agent`'s thread that have no result. The
/// calls of an aborted response are not calls: no tool ran for them.
pub(super) fn open_calls(entries: &[LogEntry], agent: AgentId) -> Vec<String> {
    let mut open = Vec::new();
    for entry in entries.iter().filter(|entry| entry.agent() == Some(agent)) {
        match wire(entry) {
            Some(Message::Assistant(response)) if response.stop_reason != StopReason::Aborted => {
                open.extend(response.content.iter().filter_map(|content| match content {
                    AssistantContent::ToolCall(call) => Some(call.id.clone()),
                    _ => None,
                }));
            }
            Some(Message::ToolResult(result)) => open.retain(|id| *id != result.tool_call_id),
            _ => {}
        }
    }
    open
}

/// Where the result of tool call `call` is stored, and its text.
pub(super) fn result_of(entries: &[LogEntry], call: &str) -> (usize, String) {
    let results = entries.iter().enumerate().filter_map(|(at, entry)| {
        let Some(Message::ToolResult(result)) = wire(entry) else {
            return None;
        };
        let text = serde_json::to_string(&result.content).expect("content serializes");
        (result.tool_call_id == call).then_some((at, text))
    });
    let results: Vec<_> = results.collect();
    assert_eq!(results.len(), 1, "one result for {call}: {results:?}");
    results[0].clone()
}

/// Where the one end record of sub-agent `child`'s run is stored, with
/// its conclusion and report.
pub(super) fn run_end(entries: &[LogEntry], child: usize) -> (usize, SubAgentConclusion, String) {
    let ends = entries.iter().enumerate().filter_map(|(at, entry)| {
        let LogEntryKind::SubAgentEnd { conclusion, report } = &entry.entry else {
            return None;
        };
        (entry.agent() == Some(AgentId::Sub(child))).then(|| (at, *conclusion, report.clone()))
    });
    let ends: Vec<_> = ends.collect();
    assert_eq!(ends.len(), 1, "one end record for {child}: {ends:?}");
    ends[0].clone()
}

/// Where the last entry of sub-agent `child`'s thread other than its end
/// record is stored.
pub(super) fn last_of(entries: &[LogEntry], child: usize) -> usize {
    let own = |entry: &&LogEntry| {
        entry.agent() == Some(AgentId::Sub(child))
            && !matches!(entry.entry, LogEntryKind::SubAgentEnd { .. })
    };
    let last = entries.iter().rposition(|entry| own(&entry));
    last.expect("the sub-agent stored entries")
}

/// The stored turn of every thread of `session`.
pub(super) fn threads(harness: &Harness, session: &str) -> Vec<String> {
    let rows = harness.persistence.stored_rows(session).into_iter();
    rows.filter(|row| row.starts_with("thread")).collect()
}

/// A session whose main agent's turn was cancelled while the foreground
/// sub-agent it waited for ran a command. Returns the command's pid.
async fn cancelled_mid_tool() -> (Harness, UnboundedReceiver<Inference>, String, u32) {
    let scratch = TempDir::new().unwrap();
    let (harness, mut requests) = held();
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "delegate it").await;
    next(&mut requests).await.answer(delegating(&["call-sub"]));
    let (run, pid_file) = endless(&scratch, "call-run");
    next(&mut requests).await.answer(run);
    let (pid, _reaper) = running(&pid_file).await;
    assert_eq!(
        open_calls(&entries(&harness, &session), AgentId::Sub(1)),
        ["call-run"]
    );

    command(&harness, &session, MAIN_CANCEL).await;
    let frames = client.pump_until_idle().await;
    assert!(notice(&frames, CANCELLED));
    eventually("the command to be gone", || !process_running(pid)).await;
    assert_no_dangling(&client.chat);
    (harness, requests, session, pid)
}

/// The user cancels a turn whose foreground sub-agent is in the middle of
/// a tool call. The sub-agent's call gets its cancelled result, its turn
/// is stored as stopped, and its run gets its end record after its own
/// entries. Then the call that waited for it gets its cancelled result
/// and the parent is stopped. The command is gone.
#[tokio::test]
async fn a_cancel_ends_a_foreground_sub_agent_that_runs_a_tool() {
    let (harness, mut requests, session, pid) = cancelled_mid_tool().await;
    let stored = entries(&harness, &session);

    assert_eq!(open_calls(&stored, AgentId::Sub(1)), Vec::<String>::new());
    assert_eq!(open_calls(&stored, AgentId::Main), Vec::<String>::new());
    let (child_result_at, child_result) = result_of(&stored, "call-run");
    assert!(
        child_result.contains("bash: cancelled by user"),
        "{child_result}"
    );
    let (end_at, conclusion, report) = run_end(&stored, 1);
    assert_eq!(conclusion, SubAgentConclusion::Failed);
    assert!(report.contains("cancelled by user"), "{report}");
    let (parent_result_at, parent_result) = result_of(&stored, "call-sub");
    assert!(parent_result.contains(CANCELLED_CALL), "{parent_result}");
    assert_eq!(last_of(&stored, 1), child_result_at);
    assert!(
        child_result_at < end_at && end_at < parent_result_at,
        "the sub-agent's entries, the run's end, the call's result: \
         {child_result_at} {end_at} {parent_result_at}"
    );
    assert_eq!(
        threads(&harness, &session),
        ["thread 1 main - stopped", "thread 2 sub 1 stopped"]
    );
    assert!(!process_running(pid), "the command still runs");
    assert!(requests.try_recv().is_err(), "the model was asked again");
    harness.host.shutdown().await;
}

/// After that cancel nothing is left for an open to settle: the next host
/// opens the session and stores nothing.
#[tokio::test]
async fn an_open_after_such_a_cancel_changes_nothing() {
    let (harness, _requests, session, _pid) = cancelled_mid_tool().await;
    harness.host.shutdown().await;
    let before = stored_state(&harness, &session);

    let revived = harness.revive(Vec::new());
    let handles = revived.host.local_handles(&session).await.unwrap();
    assert!(
        handles.registry.ids().is_empty(),
        "nothing to pick the sub-agent up for"
    );
    assert_eq!(
        handles.journal.turn(AgentId::Main),
        aj_session::TurnState::Stopped
    );
    drop(handles);
    revived.host.shutdown().await;
    assert_eq!(stored_state(&revived, &session), before);
}

/// Two foreground sub-agents of one batch, one in a tool call and one
/// waiting for the model, both end with the cancel of their parent.
#[tokio::test]
async fn a_cancel_ends_every_foreground_sub_agent_of_a_batch() {
    let scratch = TempDir::new().unwrap();
    let (harness, mut requests) = held();
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "delegate both").await;
    let batch = delegating(&["call-one", "call-two"]);
    next(&mut requests).await.answer(batch);
    let (first, _second) = (next(&mut requests).await, next(&mut requests).await);
    let (run, pid_file) = endless(&scratch, "call-run");
    first.answer(run);
    let (pid, _reaper) = running(&pid_file).await;

    command(&harness, &session, MAIN_CANCEL).await;
    client.pump_until_idle().await;
    eventually("the command to be gone", || !process_running(pid)).await;

    let stored = entries(&harness, &session);
    for (child, call) in [(1, "call-one"), (2, "call-two")] {
        assert_eq!(
            open_calls(&stored, AgentId::Sub(child)),
            Vec::<String>::new()
        );
        let (end_at, conclusion, report) = run_end(&stored, child);
        assert_eq!(conclusion, SubAgentConclusion::Failed);
        assert!(report.contains("cancelled by user"), "{report}");
        let (result_at, result) = result_of(&stored, call);
        assert!(result.contains(CANCELLED_CALL), "{result}");
        assert!(
            last_of(&stored, child) < end_at && end_at < result_at,
            "sub-agent {child}'s entries, its run's end, its call's result"
        );
    }
    result_of(&stored, "call-run");
    assert_eq!(open_calls(&stored, AgentId::Main), Vec::<String>::new());
    assert_eq!(
        threads(&harness, &session),
        [
            "thread 1 main - stopped",
            "thread 2 sub 1 stopped",
            "thread 3 sub 2 stopped"
        ]
    );
    assert_no_dangling(&client.chat);
    assert!(requests.try_recv().is_err(), "the model was asked again");
    harness.host.shutdown().await;
}

/// A background sub-agent is not its parent's turn's: a cancel of that
/// turn leaves it running, and it ends with its own report.
#[tokio::test]
async fn a_cancel_leaves_a_background_sub_agent_running() {
    let (harness, mut requests) = held();
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "kick it off").await;
    next(&mut requests).await.answer(calling(
        "delegating",
        "call-bg",
        "agent",
        serde_json::json!({"task": "look into it", "run_in_background": true}),
    ));
    // The parent's next inference and the sub-agent's first, in either
    // order. Both stay open.
    let (first, second) = (next(&mut requests).await, next(&mut requests).await);
    let parent_key = harness.main_key(&session);
    let parents =
        |inference: &Inference| inference.cache_key.as_deref() == Some(parent_key.as_str());
    let child = if parents(&first) { second } else { first };

    command(&harness, &session, MAIN_CANCEL).await;
    let handles = harness.host.local_handles(&session).await.unwrap();
    eventually("the parent's turn to be stored as stopped", || {
        handles.journal.turn(AgentId::Main) == aj_session::TurnState::Stopped
    })
    .await;
    assert_eq!(
        handles.journal.turn(AgentId::Sub(1)),
        aj_session::TurnState::Working
    );
    drop(handles);

    // Answering asserts that the inference was not cancelled.
    child.answer(finalized_text_message("the sub found nothing"));
    eventually("the run to end", || {
        let ended = |entry: &LogEntry| matches!(entry.entry, LogEntryKind::SubAgentEnd { .. });
        entries(&harness, &session).iter().any(ended)
    })
    .await;
    let (_, conclusion, report) = run_end(&entries(&harness, &session), 1);
    assert_eq!(conclusion, SubAgentConclusion::Completed);
    assert_eq!(report, "the sub found nothing");
    client.pump_until_idle().await;
    harness.host.shutdown().await;
}

/// A turn that ends without running its cancel path, here by a panic,
/// drops the sub-agents it ran inside its tool calls. Its host closes
/// their runs when the turn's task is joined, as the next open closes a
/// run a dead host left: each gets its end record, a tool call left open
/// is answered as interrupted, and the sub-agent is stored as stopped. So
/// the next open finds nothing of theirs to settle.
#[tokio::test]
async fn a_run_its_parents_turn_dropped_is_closed_when_the_turn_is_joined() {
    for stop_first in [false, true] {
        let scratch = TempDir::new().unwrap();
        let (harness, mut requests, panic_next) = held_with_panic();
        let session = harness.create().await;
        let mut client = Client::attach(&harness.host, &session).await;
        harness.prompt(&session, "delegate both").await;
        let batch = delegating(&["call-one", "call-two"]);
        next(&mut requests).await.answer(batch);
        let (first, second) = (next(&mut requests).await, next(&mut requests).await);
        let (run, pid_file) = endless(&scratch, "call-run");
        let first_id = if first.cache_key == Some(harness.child_key(&session, 1)) {
            1
        } else {
            2
        };
        first.answer(run);
        let (pid, _reaper) = running(&pid_file).await;
        if stop_first {
            command(
                &harness,
                &session,
                Command::Cancel {
                    agent: AgentId::Sub(first_id),
                },
            )
            .await;
            let handles = harness.host.local_handles(&session).await.unwrap();
            eventually("the first child to stop while still assigned", || {
                handles.journal.turn(AgentId::Sub(first_id)) == aj_session::TurnState::Stopped
            })
            .await;
        }
        // The second sub-agent's next inference panics inside the main
        // agent's turn, which runs both. The first is in its command.
        panic_next.store(true, std::sync::atomic::Ordering::SeqCst);
        let quick = serde_json::json!({"command": "true", "description": "quick"});
        second.answer(calling("checking", "call-quick", "bash", quick));
        let panicked = |frame: &Frame| {
            matches!(frame, Frame::Event { event, .. } if matches!(event.known(),
            Some(AgentEvent::Error { text, .. }) if text.contains("agent task panicked")))
        };
        let frames = frames_until(&mut client.stream, "the turn's panic", panicked).await;
        frames.into_iter().for_each(|frame| client.apply(frame));
        eventually("the command to be gone", || !process_running(pid)).await;

        let closed = |harness: &Harness| {
            let stored = entries(harness, &session);
            for child in [1, 2] {
                assert_eq!(
                    open_calls(&stored, AgentId::Sub(child)),
                    Vec::<String>::new()
                );
                let (_, conclusion, report) = run_end(&stored, child);
                assert_eq!(conclusion, SubAgentConclusion::Failed);
                assert!(report.contains("sub-agent interrupted"), "{report}");
            }
            let (_, answer) = result_of(&stored, "call-run");
            assert!(
                answer.contains(if stop_first {
                    "cancelled"
                } else {
                    "interrupted"
                }),
                "{answer}"
            );
            let threads = threads(harness, &session);
            assert_eq!(
                threads[1..],
                ["thread 2 sub 1 stopped", "thread 3 sub 2 stopped"]
            );
            let of_subs = |entry: &LogEntry| matches!(entry.agent(), Some(AgentId::Sub(_)));
            stored.into_iter().filter(of_subs).collect::<Vec<_>>()
        };
        let before = serde_json::to_value(closed(&harness)).unwrap();
        let handles = harness.host.local_handles(&session).await.unwrap();
        assert!(handles.registry.ids().is_empty(), "built again when used");
        drop(handles);
        drop(client);
        harness.host.shutdown().await;

        let revived = harness.revive(Vec::new());
        let handles = revived.host.local_handles(&session).await.unwrap();
        assert!(
            handles.registry.ids().is_empty(),
            "nothing of theirs is left"
        );
        drop(handles);
        revived.host.shutdown().await;
        assert_eq!(serde_json::to_value(closed(&revived)).unwrap(), before);
    }
}

/// The child owns successful completion, not the caller that consumes it.
#[tokio::test]
async fn a_saved_final_survives_its_callers_panic() {
    let (harness, mut requests) = held();
    let session = harness.create().await;
    let handles = harness.host.local_handles(&session).await.unwrap();
    let subscriptions = handles.agent.lock().await.event_subscriptions();
    let _panic = subscriptions.subscribe(aj_agent::bus::listener_from_sync(|event| {
        if matches!(
            event,
            AgentEvent::AgentEnd {
                agent_id: AgentId::Sub(1),
                ..
            }
        ) {
            panic!("drop caller after committed child completion");
        }
    }));
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "delegate").await;
    next(&mut requests)
        .await
        .answer(delegating(&["call-child"]));
    next(&mut requests)
        .await
        .answer(finalized_text_message("saved final evidence"));
    frames_until(&mut client.stream, "parent panic joined", |frame| {
        matches!(frame, Frame::Event { event, .. } if matches!(event.known(),
            Some(AgentEvent::Error { text, .. }) if text.contains("agent task panicked")))
    })
    .await;
    let stored = entries(&harness, &session);
    let (_, conclusion, report) = run_end(&stored, 1);
    assert_eq!(conclusion, SubAgentConclusion::Completed);
    assert_eq!(report, "saved final evidence");
    assert!(
        handles.registry.ids().is_empty(),
        "abandoned caller is not retained"
    );
    let child_entries = |all: Vec<LogEntry>| {
        all.into_iter()
            .filter(|e| e.agent() == Some(AgentId::Sub(1)))
            .collect::<Vec<_>>()
    };
    let before = serde_json::to_value(child_entries(stored)).unwrap();
    drop(handles);
    harness.host.shutdown().await;

    let revived = harness.revive(Vec::new());
    let handles = revived.host.local_handles(&session).await.unwrap();
    let after = entries(&revived, &session);
    assert!(
        result_of(&after, "call-child")
            .1
            .contains("saved final evidence")
    );
    assert_eq!(serde_json::to_value(child_entries(after)).unwrap(), before);
    assert_eq!(handles.journal.waiting(AgentId::Main).notifications(), 0);
    revived.host.shutdown().await;
}

/// Cancellation can reach a waiting caller before its continuation finishes
/// committing. The caller must observe that committed outcome after joining
/// the child, not try to replace it with a failed end.
#[tokio::test]
async fn parent_cancel_racing_child_completion_keeps_the_committed_report() {
    use tokio_util::sync::CancellationToken;
    for continuation in [false, true] {
        let (harness, mut requests) = held();
        let session = harness.create().await;
        let handles = harness.host.local_handles(&session).await.unwrap();
        let subscriptions = handles.agent.lock().await.event_subscriptions();
        let entered = CancellationToken::new();
        let release = CancellationToken::new();
        let (at_end, released) = (entered.clone(), release.clone());
        let _pause = subscriptions.subscribe(Arc::new(move |event| {
            let stop = if continuation {
                matches!(
                    event,
                    AgentEvent::MessageUpdate {
                        agent_id: AgentId::Sub(1),
                        event: aj_models::streaming::AssistantMessageEvent::Done { .. },
                        ..
                    }
                )
            } else {
                matches!(
                    event,
                    AgentEvent::AgentEnd {
                        agent_id: AgentId::Sub(1),
                        ..
                    }
                )
            };
            let (at_end, released) = (at_end.clone(), released.clone());
            Box::pin(async move {
                if stop {
                    at_end.cancel();
                    released.cancelled().await;
                }
            })
        }));
        let mut client = Client::attach(&harness.host, &session).await;
        harness.prompt(&session, "delegate").await;
        next(&mut requests)
            .await
            .answer(delegating(&["call-child"]));
        let mut child = next(&mut requests).await;
        if continuation {
            command(
                &harness,
                &session,
                Command::Cancel {
                    agent: AgentId::Sub(1),
                },
            )
            .await;
            eventually("child parked with its caller still waiting", || {
                handles.journal.turn(AgentId::Sub(1)) == aj_session::TurnState::Stopped
            })
            .await;
            command(
                &harness,
                &session,
                Command::Prompt {
                    agent: AgentId::Sub(1),
                    content: vec![UserContent::text("continue the child")],
                },
            )
            .await;
            child = next(&mut requests).await;
        }
        child.answer(finalized_text_message("already committed"));

        entered.cancelled().await;
        if !continuation {
            assert_eq!(
                run_end(&entries(&harness, &session), 1).1,
                SubAgentConclusion::Completed
            );
        }
        command(&harness, &session, MAIN_CANCEL).await;
        // Let the waiting caller react to cancellation while the child is held.
        tokio::task::yield_now().await;
        release.cancel();
        client.pump_until_idle().await;
        assert!(
            requests.try_recv().is_err(),
            "cancelled parent cannot infer"
        );
        let (_, conclusion, report) = run_end(&entries(&harness, &session), 1);
        assert_eq!(conclusion, SubAgentConclusion::Completed);
        assert_eq!(report, "already committed");
        assert_eq!(
            handles.journal.turn(AgentId::Main),
            aj_session::TurnState::Stopped
        );
        harness.host.shutdown().await;
    }
}
