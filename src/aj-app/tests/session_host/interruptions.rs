use super::*;
use aj_app::chat::SubAgentStatus;
use aj_models::provider::Provider;
use aj_models::registry::ModelInfo;
use aj_models::streaming::AssistantMessageEventStream;
use aj_models::types::{Context, Message, SimpleStreamOptions, StreamOptions};
use serde_json::json;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

pub(super) struct Inference {
    pub(super) context: Context,
    /// The prompt-cache key the request carries.
    pub(super) cache_key: Option<String>,
    stream: AssistantMessageEventStream,
    cancel: CancellationToken,
}

impl Inference {
    /// Complete a bus-silent request as a provider that observed cancellation
    /// does. Ordinary agent inference also has its own cancellation select.
    pub(super) fn finish_cancelled(&self) {
        assert!(self.cancel.is_cancelled());
        let mut message = AssistantMessage::empty();
        message.stop_reason = StopReason::Aborted;
        for step in aj_models::scripted::script_from_message(message, 0, Duration::ZERO).steps {
            self.stream.push(step.event);
        }
        self.stream.end();
    }

    pub(super) fn answer(&self, message: AssistantMessage) {
        assert!(
            !self.cancel.is_cancelled(),
            "answering a cancelled inference"
        );
        for step in aj_models::scripted::script_from_message(message, 0, Duration::ZERO).steps {
            self.stream.push(step.event);
        }
        self.stream.end();
    }
}

// Every inference stays open until the test answers it or the host cancels it.
// Receiving a request proves cancellation is aimed at an actual running turn.
struct HeldProvider {
    requests: mpsc::UnboundedSender<Inference>,
    panic_next: Arc<std::sync::atomic::AtomicBool>,
    /// Whether the provider takes raw tool calls, which Code Mode needs.
    freeform: bool,
}

impl Provider for HeldProvider {
    fn supports_freeform_tools(&self) -> bool {
        self.freeform
    }

    fn stream(&self, _: &ModelInfo, _: &Context, _: &StreamOptions) -> AssistantMessageEventStream {
        panic!("the agent supplies simple stream options");
    }

    fn stream_simple(
        &self,
        _: &ModelInfo,
        context: &Context,
        options: &SimpleStreamOptions,
    ) -> AssistantMessageEventStream {
        assert!(
            !self
                .panic_next
                .swap(false, std::sync::atomic::Ordering::SeqCst),
            "injected provider panic"
        );
        let stream = AssistantMessageEventStream::new();
        assert!(
            self.requests
                .send(Inference {
                    context: context.clone(),
                    cache_key: options.base.session_id.clone(),
                    stream: stream.clone(),
                    cancel: options.base.cancel.clone().expect("turn cancellation"),
                })
                .is_ok()
        );
        stream
    }
}

pub(super) fn held() -> (Harness, mpsc::UnboundedReceiver<Inference>) {
    let (h, requests, _) = held_with_panic();
    (h, requests)
}

pub(super) fn held_with_panic() -> (
    Harness,
    mpsc::UnboundedReceiver<Inference>,
    Arc<std::sync::atomic::AtomicBool>,
) {
    let (run, receiver, panic_next) = held_run_config(false);
    (
        Harness::with_run_config(run, Vec::new(), None, None),
        receiver,
        panic_next,
    )
}

/// [`held_with_panic`] with Code Mode on: the model is one the pinned
/// catalog runs in Code Mode, and the provider takes raw tool calls.
pub(super) fn held_in_code_mode() -> (
    Harness,
    mpsc::UnboundedReceiver<Inference>,
    Arc<std::sync::atomic::AtomicBool>,
) {
    let (mut run, receiver, panic_next) = held_run_config(true);
    let model = Arc::make_mut(&mut run.main.model_info);
    model.id = "gpt-6-astra".into();
    model.api = "openai-responses".into();
    run.main.model_key = (model.provider.clone(), model.id.clone());
    let harness = Harness::with_run_config(run, Vec::new(), None, None);
    harness.config.lock().unwrap().code_mode = true;
    (harness, receiver, panic_next)
}

fn held_run_config(
    freeform: bool,
) -> (
    RunConfigSnapshot,
    mpsc::UnboundedReceiver<Inference>,
    Arc<std::sync::atomic::AtomicBool>,
) {
    let (sender, receiver) = mpsc::unbounded_channel();
    let panic_next = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut run = snapshot(scripted(Vec::new(), 0, Duration::ZERO));
    run.main.provider = Arc::new(HeldProvider {
        requests: sender,
        panic_next: Arc::clone(&panic_next),
        freeform,
    });
    (run, receiver, panic_next)
}

/// A second host over `harness`'s store whose inferences the test answers.
pub(super) fn held_over(harness: &Harness) -> (Harness, mpsc::UnboundedReceiver<Inference>) {
    let (run, requests, _) = held_run_config(false);
    (
        harness.revive_with_run_config(run, None, LIST_WINDOW),
        requests,
    )
}

pub(super) async fn next(receiver: &mut mpsc::UnboundedReceiver<Inference>) -> Inference {
    let inference = bounded("provider request", receiver.recv()).await.unwrap();
    assert!(!inference.cancel.is_cancelled());
    inference
}

pub(super) async fn command(h: &Harness, session: &str, command: Command) {
    bounded("host command", h.host.command(session, command))
        .await
        .unwrap();
}

pub(super) async fn resume(h: &Harness, session: &str, child: usize, text: &str) {
    command(
        h,
        session,
        Command::Prompt {
            agent: AgentId::Sub(child),
            content: vec![UserContent::text(text)],
        },
    )
    .await;
}

fn apply(client: &mut Client, frames: &[Frame]) {
    for frame in frames {
        let _ = client.client.apply(&mut client.chat, frame.clone());
    }
}

/// Cancel `child`'s turn and apply the frames up to its `AgentEnd`, the
/// moment the turn ended. The host may say the child runs on: its turn's
/// task is still winding down, or a waiting input started its next turn at
/// once.
async fn cancel_turn(h: &Harness, session: &str, client: &mut Client, child: usize) -> Vec<Frame> {
    command(
        h,
        session,
        Command::Cancel {
            agent: AgentId::Sub(child),
        },
    )
    .await;
    let frames = frames_until(&mut client.stream, "child interrupted", |frame| {
        matches!(frame,
            Frame::Event { event, .. } if matches!(event.known(),
                Some(AgentEvent::AgentEnd { agent_id, assignment_pending: true, .. }) if *agent_id == AgentId::Sub(child))
        )
    })
    .await;
    apply(client, &frames);
    frames
}

/// Cancel `child`'s turn where nothing starts it again, and apply the
/// frames up to where a client knows both that its turn ended and that
/// its assignment stands. The turn's end is stored before it is
/// announced, so the `state` that says so may come before the `AgentEnd`.
async fn interrupt(h: &Harness, session: &str, client: &mut Client, child: usize) -> Vec<Frame> {
    let cancel = Command::Cancel {
        agent: AgentId::Sub(child),
    };
    command(h, session, cancel).await;
    let (mut ended, mut idle) = (false, false);
    let frames = frames_until(&mut client.stream, "child idle", |frame| {
        match frame {
            Frame::Event { event, .. } => {
                ended |= matches!(event.known(),
                    Some(AgentEvent::AgentEnd { agent_id, assignment_pending: true, .. })
                        if *agent_id == AgentId::Sub(child));
            }
            Frame::State { sub_agents, .. } => {
                idle = !sub_agents.running.contains(&child) && sub_agents.assigned.contains(&child);
            }
            _ => {}
        }
        ended && idle
    })
    .await;
    apply(client, &frames);
    assert_assigned_idle(client, child);
    frames
}

fn assert_assigned_idle(client: &Client, child: usize) {
    assert_eq!(
        sub_box(&client.canonical(), child),
        (SubAgentStatus::Running, false)
    );
    assert!(!client.client.lifecycle().is_running(AgentId::Sub(child)));
    assert!(client.client.working(), "parent must remain pending");
}

/// How many results of the parent's original call `frames` carry as
/// committed entries.
fn result_count(frames: &[Frame]) -> usize {
    let results = placed(frames).into_iter().filter(|placed| {
        let aj_session::LogEntryKind::Message { message } = &placed.entry.entry else {
            return false;
        };
        placed.entry.agent_id.is_none()
            && matches!(message.as_stored_wire(),
                Some(Message::ToolResult(result)) if result.tool_call_id == "original")
    });
    results.count()
}

fn parent_result(inference: &Inference) -> &aj_models::types::ToolResultMessage {
    let results: Vec<_> = inference
        .context
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::ToolResult(result) if result.tool_call_id == "original" => Some(result),
            _ => None,
        })
        .collect();
    assert_eq!(
        results.len(),
        1,
        "the original call must be fulfilled exactly once"
    );
    results[0]
}

async fn delegate(
    h: &Harness,
    session: &str,
    requests: &mut mpsc::UnboundedReceiver<Inference>,
) -> Inference {
    h.prompt(session, "delegate the investigation").await;
    next(requests).await.answer(calling(
        "delegating",
        "original",
        "agent",
        json!({"task":"investigate original evidence"}),
    ));
    next(requests).await
}

#[tokio::test]
async fn prompt_at_interrupted_continuation_end_runs_after_teardown() {
    let (h, mut requests) = held();
    let session = h.create().await;
    let mut client = Client::attach(&h.host, &session).await;
    let initial = delegate(&h, &session, &mut requests).await;
    let mut frames = interrupt(&h, &session, &mut client, 1).await;
    assert!(initial.cancel.is_cancelled());
    let handles = h.host.local_handles(&session).await.unwrap();
    let child = handles.registry.get(1).unwrap();
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let _subscription = bounded("child lock", child.lock()).await.subscribe({
        let entered = Arc::clone(&entered);
        let release = Arc::clone(&release);
        Arc::new(move |event| {
            let entered = Arc::clone(&entered);
            let release = Arc::clone(&release);
            Box::pin(async move {
                if matches!(
                    event,
                    AgentEvent::AgentEnd {
                        agent_id: AgentId::Sub(1),
                        assignment_pending: true,
                        ..
                    }
                ) {
                    entered.notify_one();
                    release.notified().await;
                }
            })
        })
    });
    resume(&h, &session, 1, "first continuation").await;
    let continuation = next(&mut requests).await;
    frames.extend(cancel_turn(&h, &session, &mut client, 1).await);
    bounded("held turn-end delivery", entered.notified()).await;
    assert!(continuation.cancel.is_cancelled());
    // The client sees an idle turn while its task is still winding down.
    // The accepted prompt must run after that task joins, not need another prompt.
    resume(&h, &session, 1, "resume during teardown").await;
    release.notify_one();
    let resumed = next(&mut requests).await;
    assert!(
        serde_json::to_string(&resumed.context)
            .unwrap()
            .contains("resume during teardown")
    );
    resumed.answer(finalized_text_message("verified report"));
    let parent = next(&mut requests).await;
    assert!(!parent_result(&parent).is_error);
    parent.answer(finalized_text_message("assignment completed"));
    frames.extend(client.pump_until_idle().await);
    assert_eq!(result_count(&frames), 1);
    assert_no_dangling(&client.chat);
    h.host.shutdown().await;
}

#[tokio::test]
async fn resumed_provider_panic_fails_original_call_without_cancelling_parent() {
    let (h, mut requests, panic_next) = held_with_panic();
    let session = h.create().await;
    let mut client = Client::attach(&h.host, &session).await;
    let first = delegate(&h, &session, &mut requests).await;
    let mut frames = interrupt(&h, &session, &mut client, 1).await;
    assert!(first.cancel.is_cancelled());
    panic_next.store(true, std::sync::atomic::Ordering::SeqCst);
    resume(&h, &session, 1, "resume and encounter provider panic").await;
    let parent = next(&mut requests).await;
    assert!(!panic_next.load(std::sync::atomic::Ordering::SeqCst));
    assert!(parent_result(&parent).is_error);
    parent.answer(finalized_text_message("continuing after child failure"));
    frames.extend(client.pump_until_idle().await);
    assert_eq!(result_count(&frames), 1);
    assert!(!notice(&frames, CANCELLED));
    assert!(
        assistant_rows(&client.chat, AgentId::Main)
            .iter()
            .any(|text| text == "continuing after child failure")
    );
    assert_no_dangling(&client.chat);
    h.host.shutdown().await;
}

#[tokio::test]
async fn queued_follow_up_survives_successful_initial_assignment_completion() {
    let (h, mut requests) = held();
    let session = h.create().await;
    let mut client = Client::attach(&h.host, &session).await;
    let child = delegate(&h, &session, &mut requests).await;
    resume(&h, &session, 1, "follow up after the original report").await;
    assert!(!child.cancel.is_cancelled());
    child.answer(finalized_text_message("original report"));

    // The parent and the queued child turn can reach inference in either order.
    let a = next(&mut requests).await;
    let b = next(&mut requests).await;
    let is_parent = |request: &Inference| {
        request.context.messages.iter().any(|message|
        matches!(message, Message::ToolResult(result) if result.tool_call_id == "original"))
    };
    assert_ne!(is_parent(&a), is_parent(&b));
    let (parent, follow_up) = if is_parent(&a) { (a, b) } else { (b, a) };
    assert!(!parent_result(&parent).is_error);
    assert!(
        serde_json::to_string(&parent_result(&parent).content)
            .unwrap()
            .contains("original report")
    );
    let context = serde_json::to_string(&follow_up.context).unwrap();
    assert!(context.contains("follow up after the original report"));
    assert!(context.contains("original report"));
    parent.answer(finalized_text_message("parent finished"));
    let mut frames = client.pump_until_idle().await;
    assert!(
        !follow_up.cancel.is_cancelled(),
        "completing the parent must not cancel queued child work"
    );
    follow_up.answer(finalized_text_message("follow-up report"));
    let completion = frames_until(&mut client.stream, "follow-up report", |frame| {
        matches!(frame, Frame::Event { event, .. } if matches!(event.known(),
            Some(AgentEvent::AgentEnd { agent_id: AgentId::Sub(1), .. })))
    })
    .await;
    apply(&mut client, &completion);
    frames.extend(completion);
    assert!(
        assistant_rows(&client.chat, AgentId::Sub(1))
            .iter()
            .any(|text| text == "follow-up report")
    );
    assert_eq!(result_count(&frames), 1);
    assert!(!notice(&frames, CANCELLED));
    h.host.shutdown().await;
}

/// A follow-up that was queued before the user cancelled the child's turn
/// waits with the stopped child: the cancel is the later word, so nothing
/// starts a turn for it. The next message to the child runs one turn that
/// takes both, and its end fulfils the original call.
#[tokio::test]
async fn a_follow_up_queued_before_a_cancel_waits_for_the_next_message() {
    for continued in [false, true] {
        let (h, mut requests) = held();
        let session = h.create().await;
        let mut client = Client::attach(&h.host, &session).await;
        let initial = delegate(&h, &session, &mut requests).await;
        let mut frames = Vec::new();
        let running = if continued {
            frames.extend(interrupt(&h, &session, &mut client, 1).await);
            assert!(initial.cancel.is_cancelled());
            resume(&h, &session, 1, "continue investigating").await;
            next(&mut requests).await
        } else {
            initial
        };
        resume(&h, &session, 1, "queued follow-up evidence").await;
        assert!(!running.cancel.is_cancelled());
        frames.extend(interrupt(&h, &session, &mut client, 1).await);
        assert!(running.cancel.is_cancelled());
        assert_eq!(result_count(&frames), 0);
        held_back(&h, &session, &mut requests).await;
        let handles = h.host.local_handles(&session).await.unwrap();
        let waiting = handles.journal.all_waiting();
        assert!(
            matches!(&waiting[..], [(AgentId::Sub(1), list)] if list.input().is_some()),
            "the follow-up still waits"
        );

        resume(&h, &session, 1, "go on with it").await;
        let awakened = next(&mut requests).await;
        let context = serde_json::to_string(&awakened.context).unwrap();
        assert!(context.contains("queued follow-up evidence"));
        assert!(context.contains("go on with it"));
        awakened.answer(finalized_text_message("follow-up evidence verified"));
        let parent = next(&mut requests).await;
        assert!(!parent_result(&parent).is_error);
        assert!(
            serde_json::to_string(&parent_result(&parent).content)
                .unwrap()
                .contains("follow-up evidence verified")
        );
        parent.answer(finalized_text_message("completed after the message"));
        frames.extend(client.pump_until_idle().await);
        assert_eq!(result_count(&frames), 1);
        assert_no_dangling(&client.chat);
        h.host.shutdown().await;
    }
}

/// Assert that nothing started a turn for sub-agent 1, which is stopped
/// while its parent's call still waits for it. The parent's turn runs, so
/// the session's row cannot say this: the driver is given a moment to
/// start a turn, and the model must not have been asked.
async fn held_back(h: &Harness, session: &str, requests: &mut mpsc::UnboundedReceiver<Inference>) {
    let fence = Command::Goal(aj_agent::goal::GoalAction::Get.into());
    command(h, session, fence).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(requests.try_recv().is_err(), "a turn started by itself");
    let handles = h.host.local_handles(session).await.unwrap();
    let turn = handles.journal.turn(AgentId::Sub(1));
    assert_eq!(turn, aj_session::TurnState::Stopped);
}

/// A foreground child whose turn the user cancelled is stopped, and the
/// end of a command it started in the background does not wake it: the
/// notification waits. A message to the child runs a turn that takes it,
/// and that turn's end fulfils the original call.
#[tokio::test]
async fn a_task_notice_waits_for_a_stopped_assignment_and_a_message_fulfills_the_call() {
    let (h, mut requests) = held();
    let session = h.create().await;
    let mut client = Client::attach(&h.host, &session).await;
    let child = delegate(&h, &session, &mut requests).await;
    let gate = h._dir.path().join("evidence-gate");
    child.answer(calling("wait for evidence", "wait", "bash", json!({
        // Opened for reading and writing, which does not wait for a writer,
        // so the read can give up should nobody release it.
        "command": format!("mkfifo {gate:?}; exec 3<>{gate:?}; read -r -t 120 evidence <&3; printf '%s' \"$evidence\""),
        "description": "collect evidence", "run_in_background": true
    })));
    let running = next(&mut requests).await;
    let handles = h.host.local_handles(&session).await.unwrap();
    let tasks = handles.task_registry.snapshot();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].owner, AgentId::Sub(1));
    assert_eq!(tasks[0].status, TaskStatus::Running);
    let mut frames = interrupt(&h, &session, &mut client, 1).await;
    assert!(running.cancel.is_cancelled());
    bounded("evidence FIFO ready", async {
        while !gate.exists() {
            tokio::task::yield_now().await;
        }
    })
    .await;
    bounded(
        "release evidence",
        tokio::task::spawn_blocking(move || {
            std::fs::OpenOptions::new()
                .write(true)
                .open(gate)
                .unwrap()
                .write_all(b"verified background evidence\n")
                .unwrap();
        }),
    )
    .await
    .unwrap();
    let ended = handles.task_registry.wait_terminal(tasks[0].id);
    bounded("the command to end", ended).await;
    bounded("the notification to be saved", async {
        while waiting_notices(&handles.journal, AgentId::Sub(1)) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await;
    held_back(&h, &session, &mut requests).await;
    assert_eq!(waiting_notices(&handles.journal, AgentId::Sub(1)), 1);

    resume(&h, &session, 1, "what did the evidence say?").await;
    let awakened = next(&mut requests).await;
    let context = serde_json::to_string(&awakened.context).unwrap();
    assert!(context.contains("verified background evidence"));
    awakened.answer(finalized_text_message("background evidence report"));
    let parent = next(&mut requests).await;
    assert!(!parent_result(&parent).is_error);
    assert!(
        serde_json::to_string(&parent_result(&parent).content)
            .unwrap()
            .contains("background evidence report")
    );
    parent.answer(finalized_text_message("completed after the message"));
    frames.extend(client.pump_until_idle().await);
    assert_eq!(result_count(&frames), 1);
    assert_no_dangling(&client.chat);
    h.host.shutdown().await;
}

#[tokio::test]
async fn interrupting_then_killing_one_foreground_sibling_leaves_the_other_live() {
    let (h, mut requests) = held();
    let session = h.create().await;
    let mut client = Client::attach(&h.host, &session).await;
    h.prompt(&session, "investigate two independent clues")
        .await;
    let mut calls = calling(
        "two investigators",
        "original",
        "agent",
        json!({"task":"first clue"}),
    );
    calls.content.push(AssistantContent::ToolCall(ToolCall {
        is_raw: false,
        id: "sibling".into(),
        name: "agent".into(),
        arguments: json!({"task":"second clue"}),
    }));
    next(&mut requests).await.answer(calls);
    let a = next(&mut requests).await;
    let b = next(&mut requests).await;
    let first_clue = |request: &Inference| {
        serde_json::to_string(&request.context)
            .unwrap()
            .contains("first clue")
    };
    assert_ne!(first_clue(&a), first_clue(&b));
    let (first, sibling) = if first_clue(&a) { (a, b) } else { (b, a) };
    let mut frames = interrupt(&h, &session, &mut client, 1).await;
    assert!(first.cancel.is_cancelled());
    assert!(!sibling.cancel.is_cancelled());
    command(
        &h,
        &session,
        Command::KillAgent {
            agent: AgentId::Sub(1),
        },
    )
    .await;
    assert!(!sibling.cancel.is_cancelled());
    sibling.answer(finalized_text_message("second clue verified"));
    let parent = next(&mut requests).await;
    assert!(
        serde_json::to_string(&parent_result(&parent).content)
            .unwrap()
            .to_lowercase()
            .contains("cancel")
    );
    let results: Vec<_> = parent
        .context
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::ToolResult(result) if result.tool_call_id == "sibling" => Some(result),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 1);
    assert!(!results[0].is_error);
    assert!(
        serde_json::to_string(&results[0].content)
            .unwrap()
            .contains("second clue verified")
    );
    parent.answer(finalized_text_message("both outcomes received"));
    frames.extend(client.pump_until_idle().await);
    assert_eq!(result_count(&frames), 1);
    assert!(!notice(&frames, CANCELLED));
    assert!(errors(&frames).is_empty());
    h.host.shutdown().await;
}

#[tokio::test]
async fn repeated_interruptions_reattach_and_resume_fulfill_the_original_call_once() {
    let (h, mut requests) = held();
    let session = h.create().await;
    let mut client = Client::attach(&h.host, &session).await;
    let first = delegate(&h, &session, &mut requests).await;
    let mut frames = interrupt(&h, &session, &mut client, 1).await;
    assert!(first.cancel.is_cancelled());
    assert_eq!(result_count(&frames), 0);
    assert!(
        requests.try_recv().is_err(),
        "interrupt must not wake parent inference"
    );

    let cursor = client.client.cursor().unwrap().clone();
    client.reattach(&h.host, cursor).await;
    assert_assigned_idle(&client, 1);
    let mut fresh = Client::attach(&h.host, &session).await;
    assert_assigned_idle(&fresh, 1);

    resume(&h, &session, 1, "check the second clue").await;
    let second = next(&mut requests).await;
    let context = serde_json::to_string(&second.context).unwrap();
    assert!(context.contains("investigate original evidence"));
    assert!(context.contains("check the second clue"));
    frames.extend(interrupt(&h, &session, &mut client, 1).await);
    assert!(second.cancel.is_cancelled());
    assert_eq!(result_count(&frames), 0);
    assert!(requests.try_recv().is_err());

    resume(&h, &session, 1, "finish with both clues").await;
    let final_child = next(&mut requests).await;
    let context = serde_json::to_string(&final_child.context).unwrap();
    for text in [
        "investigate original evidence",
        "check the second clue",
        "finish with both clues",
    ] {
        assert!(context.contains(text), "lost context: {text}");
    }
    final_child.answer(finalized_text_message("both clues verified"));
    let parent = next(&mut requests).await;
    let result = parent_result(&parent);
    assert!(!result.is_error);
    assert!(
        serde_json::to_string(&result.content)
            .unwrap()
            .contains("both clues verified")
    );
    parent.answer(finalized_text_message("investigation complete"));
    frames.extend(client.pump_until_idle().await);
    fresh.pump_until_idle().await;
    assert_eq!(result_count(&frames), 1);
    assert_eq!(
        sub_report(&client.canonical(), 1).as_deref(),
        Some("both clues verified")
    );
    assert_eq!(
        sub_box(&client.canonical(), 1),
        (SubAgentStatus::Done, true)
    );
    assert_eq!(
        sub_report(&fresh.canonical(), 1),
        sub_report(&client.canonical(), 1)
    );
    assert_no_dangling(&client.chat);
    assert!(errors(&frames).is_empty());
    assert!(requests.try_recv().is_err());
    h.host.shutdown().await;
}

#[tokio::test]
async fn kill_paused_or_resumed_child_releases_parent_with_one_cancellation_result() {
    for running in [false, true] {
        let (h, mut requests) = held();
        let session = h.create().await;
        let mut client = Client::attach(&h.host, &session).await;
        let first = delegate(&h, &session, &mut requests).await;
        let mut frames = interrupt(&h, &session, &mut client, 1).await;
        assert!(first.cancel.is_cancelled());
        assert_eq!(result_count(&frames), 0);
        let continuation = if running {
            resume(&h, &session, 1, "continue investigating").await;
            Some(next(&mut requests).await)
        } else {
            None
        };
        command(
            &h,
            &session,
            Command::KillAgent {
                agent: AgentId::Sub(1),
            },
        )
        .await;
        let parent = next(&mut requests).await;
        if let Some(continuation) = continuation {
            assert!(continuation.cancel.is_cancelled());
        }
        // The call reads the bare reason. Only the run's end record says
        // that the sub-agent failed.
        let result = serde_json::to_string(&parent_result(&parent).content).unwrap();
        assert!(
            result.contains("sub-agent assignment cancelled by user")
                && !result.contains("sub-agent failed:"),
            "{result}"
        );
        parent.answer(finalized_text_message("acknowledged cancellation"));
        frames.extend(client.pump_until_idle().await);
        assert_eq!(result_count(&frames), 1);
        assert!(
            assistant_rows(&client.chat, AgentId::Main)
                .iter()
                .any(|text| text == "acknowledged cancellation")
        );
        assert_no_dangling(&client.chat);
        assert!(errors(&frames).is_empty());
        assert!(requests.try_recv().is_err());
        h.host.shutdown().await;
    }
}

#[tokio::test]
async fn parent_cancel_stops_paused_and_resumed_assignments_but_preserves_detached_work() {
    for resumed in [false, true] {
        let (h, mut requests) = held();
        let session = h.create().await;
        let mut client = Client::attach(&h.host, &session).await;
        h.prompt(&session, "start independent work then delegate")
            .await;
        next(&mut requests).await.answer(calling(
            "background shell",
            "shell",
            "bash",
            json!({
                "command":"mkfifo interruption-gate; exec 3<>interruption-gate; read -r -t 120 value <&3",
                "description":"wait on a FIFO nobody writes", "run_in_background":true
            }),
        ));
        next(&mut requests).await.answer(calling(
            "background agent",
            "background",
            "agent",
            json!({
                "task":"independent background investigation", "run_in_background":true
            }),
        ));
        // Detached child and parent can request inference in either order.
        let a = next(&mut requests).await;
        let b = next(&mut requests).await;
        let is_background = |request: &Inference| {
            request.context.messages.iter().any(|message| {
                matches!(message,
            Message::User(user) if user.content.iter().any(|content| matches!(content,
                UserContent::Text(text) if text.text == "independent background investigation")))
            })
        };
        assert_ne!(is_background(&a), is_background(&b));
        let (background, parent) = if is_background(&a) { (a, b) } else { (b, a) };
        parent.answer(calling(
            "foreground agent",
            "original",
            "agent",
            json!({"task":"investigate original evidence"}),
        ));
        let foreground = next(&mut requests).await;
        let mut frames = interrupt(&h, &session, &mut client, 2).await;
        assert!(foreground.cancel.is_cancelled());
        let continuation = if resumed {
            resume(&h, &session, 2, "continue foreground investigation").await;
            Some(next(&mut requests).await)
        } else {
            None
        };
        let handles = h.host.local_handles(&session).await.unwrap();
        let tasks = handles.task_registry.snapshot();
        assert_eq!(tasks.len(), 2);
        assert!(tasks.iter().all(|task| task.status == TaskStatus::Running));
        assert!(
            tasks
                .iter()
                .any(|task| matches!(task.kind, TaskKind::Bash { .. }))
        );
        assert!(
            tasks
                .iter()
                .any(|task| matches!(task.kind, TaskKind::Agent { agent_id: 1, .. }))
        );
        assert!(!background.cancel.is_cancelled());

        command(
            &h,
            &session,
            Command::Cancel {
                agent: AgentId::Main,
            },
        )
        .await;
        frames.extend(client.pump_until_idle().await);
        if let Some(continuation) = continuation {
            assert!(
                continuation.cancel.is_cancelled(),
                "parent cancellation must reach resumed work"
            );
        }
        assert!(
            !background.cancel.is_cancelled(),
            "detached inference survives parent cancellation"
        );
        for task in tasks {
            assert_eq!(
                handles.task_registry.status(task.id),
                Some(TaskStatus::Running)
            );
        }
        assert!(!client.client.lifecycle().is_running(AgentId::Sub(2)));
        assert_ne!(sub_box(&client.canonical(), 2).0, SubAgentStatus::Running);
        assert!(notice(&frames, CANCELLED));
        assert!(errors(&frames).is_empty());
        assert!(
            requests.try_recv().is_err(),
            "cancelled foreground assignment must not resume parent"
        );
        h.host.shutdown().await;
    }
}

/// A cancel of the main agent ends the foreground run its call waited
/// for. A sub-agent that was mid-inference stores its aborted response
/// and is stopped, as one the user interrupted before already is. The
/// run's end is stored after the sub-agent's entries and says it was
/// cancelled, so a client that attaches afterwards shows the run as the
/// client that watched does: failed, with the same report.
#[tokio::test]
async fn parent_cancel_ends_the_foreground_run_its_call_waited_for() {
    for interrupted_first in [false, true] {
        let (h, mut requests) = held();
        let session = h.create().await;
        let mut watcher = Client::attach(&h.host, &session).await;
        let child = delegate(&h, &session, &mut requests).await;
        if interrupted_first {
            interrupt(&h, &session, &mut watcher, 1).await;
        }
        command(
            &h,
            &session,
            Command::Cancel {
                agent: AgentId::Main,
            },
        )
        .await;
        let frames = watcher.pump_until_idle().await;
        assert!(!watcher.client.working(), "the main turn stopped");
        assert!(child.cancel.is_cancelled());
        assert!(notice(&frames, CANCELLED));

        let late = Client::attach(&h.host, &session).await;
        let watched = sub_box(&watcher.canonical(), 1);
        assert_eq!(watched, (SubAgentStatus::Failed, true));
        assert_eq!(sub_box(&late.canonical(), 1), watched);
        // The convergent tier masks only rows no entry stands for, here
        // the cancel's notice. A sub-agent's box, its status and its
        // report are compared in full.
        aj_app::test_support::assert_convergent_eq(
            &late.canonical().convergent(),
            &watcher.canonical().convergent(),
            "a client attached after the cancel against one that watched",
        );

        // The store holds the run's one end record, after the sub-agent's
        // own entries and before the cancelled result of the call that
        // waited for it.
        let stored = h.persistence.read_entries(&session).expect("read");
        let stored = serde_json::to_value(stored).expect("entries serialize");
        let stored = stored.as_array().expect("an array of entries");
        let kind = |entry: &serde_json::Value| entry["type"].as_str().map(str::to_owned);
        let ends: Vec<_> = stored
            .iter()
            .enumerate()
            .filter(|(_, entry)| kind(entry).as_deref() == Some("sub_agent_end"))
            .collect();
        assert_eq!(ends.len(), 1, "one end record: {stored:#?}");
        let (end_at, end) = ends[0];
        assert_eq!(end["conclusion"], "failed", "{end:#}");
        let report = end["report"].as_str().expect("the run's report");
        assert!(report.contains("cancelled by user"), "{report}");
        let of_child = |entry: &serde_json::Value| entry["agent_id"] == 1;
        let child_at = stored.iter().rposition(of_child);
        assert_eq!(child_at, Some(end_at), "the end is the run's last entry");
        let aborted = stored[..end_at].iter().rfind(|entry| of_child(entry));
        let aborted = aborted.expect("the sub-agent's last entry before the end");
        assert_eq!(aborted["message"]["stop_reason"], "Aborted", "{aborted:#}");
        let rows = h.persistence.stored_rows(&session);
        assert_eq!(
            rows[..2],
            ["thread 1 main - stopped", "thread 2 sub 1 stopped"]
        );
        let result_at = stored
            .iter()
            .position(|entry| entry.to_string().contains("agent: cancelled by user"))
            .expect("the call's cancelled result");
        assert!(end_at < result_at, "the end precedes the result");

        assert_no_dangling(&watcher.chat);
        assert_no_dangling(&late.chat);
        assert!(requests.try_recv().is_err());
        h.host.shutdown().await;
    }
}

/// A cancel of the main agent also ends a continuation of its foreground
/// sub-agent that the host drives in a task of its own. The run's end
/// record waits for that turn: it is stored after the aborted response
/// the continuation stores, however long that takes.
#[tokio::test]
async fn parent_cancel_stores_the_runs_end_after_a_continuation_the_host_drives() {
    let (h, mut requests) = held();
    let session = h.create().await;
    let mut watcher = Client::attach(&h.host, &session).await;
    delegate(&h, &session, &mut requests).await;
    interrupt(&h, &session, &mut watcher, 1).await;
    // The continuation's cancel path is held where it announces its
    // aborted response, which is before it stores it.
    let handles = h.host.local_handles(&session).await.unwrap();
    let child = handles.registry.get(1).unwrap();
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let _subscription = bounded("child lock", child.lock()).await.subscribe({
        let (entered, release) = (Arc::clone(&entered), Arc::clone(&release));
        Arc::new(move |event| {
            let (entered, release) = (Arc::clone(&entered), Arc::clone(&release));
            Box::pin(async move {
                let aborted = matches!(&event, AgentEvent::MessageUpdate {
                    agent_id: AgentId::Sub(1), event, ..
                } if event.is_terminal());
                if aborted {
                    entered.notify_one();
                    release.notified().await;
                }
            })
        })
    });
    resume(&h, &session, 1, "carry on").await;
    let continuation = next(&mut requests).await;
    command(
        &h,
        &session,
        Command::Cancel {
            agent: AgentId::Main,
        },
    )
    .await;
    bounded("the continuation's cancel path", entered.notified()).await;
    assert!(continuation.cancel.is_cancelled());
    // Time for a call that did not wait to store the run's end.
    tokio::time::sleep(Duration::from_millis(100)).await;
    release.notify_one();
    watcher.pump_until_idle().await;

    let stored = h.persistence.read_entries(&session).expect("read");
    let of_child: Vec<_> = stored
        .iter()
        .filter(|entry| entry.agent() == Some(AgentId::Sub(1)))
        .collect();
    let [.., aborted, end] = of_child.as_slice() else {
        panic!("the sub-agent stored its run: {of_child:#?}");
    };
    assert!(
        matches!(&aborted.entry, aj_session::LogEntryKind::Message { message }
            if matches!(message.as_stored_wire(), Some(Message::Assistant(response))
                if response.stop_reason == aj_models::types::StopReason::Aborted)),
        "{aborted:#?}"
    );
    assert!(
        matches!(end.entry, aj_session::LogEntryKind::SubAgentEnd { .. }),
        "the end record is the run's last entry: {end:#?}"
    );
    assert_no_dangling(&watcher.chat);
    drop(handles);
    h.host.shutdown().await;
}

/// The frames up to the `state` that says whether `child` runs, applied.
async fn until_running(client: &mut Client, child: usize, running: bool) {
    let frames = frames_until(&mut client.stream, "the host to say who runs", |frame| {
        matches!(frame,
            Frame::State { sub_agents, .. } if sub_agents.running.contains(&child) == running)
    })
    .await;
    apply(client, &frames);
}

/// What a client shows of who runs and of each sub-agent's box.
fn shown_of_sub_agents(
    client: &Client,
) -> (Vec<bool>, Vec<(SubAgentStatus, bool)>, Vec<Option<String>>) {
    let state = client.canonical();
    let life = client.client.lifecycle();
    let agents = [AgentId::Main, AgentId::Sub(1), AgentId::Sub(2)];
    (
        agents.map(|agent| life.is_running(agent)).to_vec(),
        [1, 2].map(|child| sub_box(&state, child)).to_vec(),
        [1, 2].map(|child| sub_report(&state, child)).to_vec(),
    )
}

/// Which agents run is what the host's `state` says, and a sub-agent's box
/// follows its entries and that. So a client that was away while one
/// sub-agent's turn ended, another's started and ended, and a third turn
/// started agrees with one that attaches afresh and with one that watched:
/// on every box and on every running mark, then and once the turn in flight
/// ends.
#[tokio::test]
async fn a_client_that_was_away_agrees_with_a_fresh_one_on_boxes_and_running_marks() {
    let (h, mut requests) = held();
    let session = h.create().await;
    let mut watching = Client::attach(&h.host, &session).await;
    let mut away = Client::attach(&h.host, &session).await;
    let first = delegate(&h, &session, &mut requests).await;
    // It watches the first run start: the host says so, and the run's
    // spawn entry arrives.
    let (mut said, mut spawned) = (false, false);
    let frames = frames_until(&mut away.stream, "the first run to start", |frame| {
        match frame {
            Frame::State { sub_agents, .. } => said = sub_agents.running.contains(&1),
            Frame::Entries { .. } => {
                let spawn = |placed: &aj_session::PlacedEntry| {
                    matches!(
                        placed.entry.entry,
                        aj_session::LogEntryKind::SubAgentSpawn { .. }
                    )
                };
                spawned |= placed(std::slice::from_ref(frame)).iter().any(spawn);
            }
            _ => {}
        }
        said && spawned
    })
    .await;
    apply(&mut away, &frames);
    assert!(away.client.lifecycle().is_running(AgentId::Sub(1)));
    assert_eq!(sub_box(&away.canonical(), 1).0, SubAgentStatus::Running);
    let cursor = away.client.cursor().expect("a position to come back with");

    // While it is away: the first sub-agent's turn and run end, a second
    // sub-agent's run starts and ends, the main turn ends, and the first
    // sub-agent is prompted again.
    first.answer(finalized_text_message("first report"));
    next(&mut requests).await.answer(calling(
        "delegating again",
        "second",
        "agent",
        json!({"task": "investigate more"}),
    ));
    next(&mut requests)
        .await
        .answer(finalized_text_message("second report"));
    next(&mut requests)
        .await
        .answer(finalized_text_message("both reported"));
    watching.pump_until_idle().await;
    resume(&h, &session, 1, "keep going").await;
    let side = next(&mut requests).await;
    until_running(&mut watching, 1, true).await;

    away.reattach(&h.host, cursor).await;
    let mut fresh = Client::attach(&h.host, &session).await;
    let done = (SubAgentStatus::Done, true);
    let expected = (
        vec![false, true, false],
        vec![done, done],
        vec![
            Some("first report".to_string()),
            Some("second report".to_string()),
        ],
    );
    for client in [&away, &fresh, &watching] {
        assert_eq!(shown_of_sub_agents(client), expected);
    }
    aj_app::test_support::assert_convergent_eq(
        &away.canonical().convergent(),
        &fresh.canonical().convergent(),
        "back with a cursor against attached afresh",
    );

    // The turn in flight ends with all three attached.
    side.answer(finalized_text_message("a side remark"));
    let expected = (vec![false, false, false], expected.1, expected.2);
    for client in [&mut away, &mut fresh, &mut watching] {
        until_running(client, 1, false).await;
        assert_eq!(shown_of_sub_agents(client), expected);
        assert_no_dangling(&client.chat);
    }
    for client in [&away, &fresh] {
        aj_app::test_support::assert_convergent_eq(
            &client.canonical().convergent(),
            &watching.canonical().convergent(),
            "against the client that watched",
        );
    }
    h.host.shutdown().await;
}
