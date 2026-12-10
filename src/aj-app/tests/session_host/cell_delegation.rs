//! A foreground sub-agent that a Code Mode cell started belongs to the
//! cell's nested `agent` call, which can outlive the turn that opened the
//! cell. Its run is ended once, by that call while the call lives and by
//! the host once the call is gone.
//!
//! The claims are about what the store holds, so they are asserted on the
//! stored entries, on the stored turn of each thread and on the command's
//! process.

use super::delegation_cancel::{entries, open_calls, result_of, run_end, running, threads};
use super::interruptions::{Inference, command, held_in_code_mode, next};
use super::sub_agents::said;
use super::tasks::{eventually, gated};
use super::*;
use aj_agent::events::SubAgentConclusion;
use aj_session::{LogEntry, LogEntryKind, TurnState};
use aj_tools::testing::Reaper;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::mpsc::UnboundedReceiver;

const TASK: &str = "look into it";

/// A raw `exec` call that runs `source`. The cell never yields by a
/// timer, so only the script decides when it does.
fn exec(call: &str, source: &str) -> AssistantMessage {
    let source = format!("// @exec: {{\"yield_time_ms\": 600000}}\n{source}");
    let mut message = calling("scripting", call, "exec", serde_json::json!(source));
    for content in &mut message.content {
        if let AssistantContent::ToolCall(call) = content {
            call.is_raw = true;
        }
    }
    message
}

#[tokio::test]
async fn refused_task_allocation_terminates_a_yielded_cell() {
    let (harness, mut requests, _) = held_in_code_mode();
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "open a cell").await;
    let inference = next(&mut requests).await;
    harness.persistence.refuse_sqlite_task_allocations(true);
    inference.answer(exec(
        "call-exec",
        "yield_control(); await new Promise(() => {});",
    ));
    let parent = next(&mut requests).await;
    let context = serde_json::to_string(&parent.context.messages).unwrap();
    assert!(
        context.contains("injected task allocation failure"),
        "{context}"
    );
    parent.answer(finalized_text_message("cell refused"));
    client.pump_until_idle().await;
    let handles = harness.host.local_handles(&session).await.unwrap();
    assert!(handles.task_registry.snapshot().is_empty());
    assert_eq!(handles.log.lock().await.last_task_id().unwrap(), 0);
    assert!(handles.journal.all_waiting().is_empty());
    harness.host.shutdown().await;
}

/// A session whose main agent opened a cell that delegates [`TASK`] and
/// hands the report on, and whose sub-agent is in a command that ends
/// when `gate` exists.
struct Delegated {
    harness: Harness,
    requests: UnboundedReceiver<Inference>,
    panic_next: Arc<AtomicBool>,
    session: String,
    client: Client,
    gate: PathBuf,
    pid: u32,
    _reaper: Reaper,
    _scratch: TempDir,
}

/// Start the delegation. With `yields` the cell yields before it
/// delegates and the main agent's turn has ended. Without, the turn is
/// still inside its `exec` call.
async fn delegated(yields: bool) -> Delegated {
    let scratch = TempDir::new().unwrap();
    let (harness, mut requests, panic_next) = held_in_code_mode();
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "open a cell").await;
    let script = format!(
        "{}const report = await tools.agent({{task: \"{TASK}\"}});\ntext(report.content[0].text);",
        if yields { "yield_control();\n" } else { "" }
    );
    next(&mut requests).await.answer(exec("call-exec", &script));

    // The sub-agent's first inference, and with a cell that yielded the
    // main agent's next, in either order.
    let delegate = |inference: &Inference| said(inference).contains(&TASK.to_string());
    let first = next(&mut requests).await;
    let (child, main) = match yields {
        false => (first, None),
        true => {
            let second = next(&mut requests).await;
            match delegate(&first) {
                true => (first, Some(second)),
                false => (second, Some(first)),
            }
        }
    };
    assert!(delegate(&child), "the sub-agent was given the task");

    let gate = scratch.path().join("gate");
    let pid_file = scratch.path().join("pid");
    let run = format!("echo $$ > '{}'; {}", pid_file.display(), gated(&gate));
    let args = serde_json::json!({"command": run, "timeout": 300, "description": "run"});
    child.answer(exec(
        "call-run",
        &format!("await tools.bash({args});\ntext(\"ran\");"),
    ));
    let (pid, reaper) = running(&pid_file).await;

    if let Some(main) = main {
        main.answer(finalized_text_message("the cell is open"));
        client.pump_until_idle().await;
    }
    Delegated {
        harness,
        requests,
        panic_next,
        session,
        client,
        gate,
        pid,
        _reaper: reaper,
        _scratch: scratch,
    }
}

impl Delegated {
    fn stored(&self) -> Vec<LogEntry> {
        entries(&self.harness, &self.session)
    }

    /// The run of the sub-agent is as its call left it: working, with its
    /// `exec` call open, no end record, and its live agent retained.
    async fn assert_child_untouched(&self) {
        let stored = self.stored();
        let ends = stored.iter().filter(|entry| is_end(entry)).count();
        assert_eq!(ends, 0, "the run has no end record");
        assert_eq!(open_calls(&stored, AgentId::Sub(1)), ["call-run"]);
        let handles = self.harness.host.local_handles(&self.session).await;
        let handles = handles.unwrap();
        assert_eq!(handles.journal.turn(AgentId::Sub(1)), TurnState::Working);
        assert_eq!(handles.registry.ids(), [1], "the sub-agent is retained");
        assert!(process_running(self.pid), "its command runs");
    }

    /// Stop the cell's task, as the user does from the task list, and
    /// wait for the run to end. The turn that tells the main agent its
    /// cell was cancelled is answered only after, so no turn is joined
    /// before the run has ended.
    async fn stop_cell(&mut self) {
        let task = self.cell_task().await;
        let kill = Command::KillTask { task };
        command(&self.harness, &self.session, kill).await;
        let told = next(&mut self.requests).await;
        self.run_ended().await;
        told.answer(finalized_text_message("noted"));
        self.client.pump_until_idle().await;
    }

    /// The id of the cell's background task.
    async fn cell_task(&self) -> usize {
        let handles = self.harness.host.local_handles(&self.session).await;
        let tasks = handles.unwrap().task_registry.snapshot();
        let cells = tasks
            .iter()
            .filter(|task| matches!(task.kind, TaskKind::CodeMode { .. }));
        let cells: Vec<_> = cells.collect();
        assert_eq!(cells.len(), 1, "{tasks:?}");
        assert_eq!(cells[0].status, TaskStatus::Running);
        cells[0].id
    }

    async fn run_ended(&self) {
        eventually("the run to end", || self.stored().iter().any(is_end)).await;
    }

    /// The run ended once and nothing of the sub-agent goes on: every
    /// call of its thread has one result, its command is gone, its turn
    /// is stored as stopped and the model is not asked again. Returns the
    /// run's report.
    async fn assert_child_ended_failed(&mut self) -> String {
        self.run_ended().await;
        let pid = self.pid;
        eventually("the command to be gone", || !process_running(pid)).await;
        let stored = self.stored();
        let (end_at, conclusion, report) = run_end(&stored, 1);
        assert_eq!(conclusion, SubAgentConclusion::Failed);
        assert_eq!(open_calls(&stored, AgentId::Sub(1)), Vec::<String>::new());
        result_of(&stored, "call-run");
        let rows = threads(&self.harness, &self.session);
        assert_eq!(rows[1], "thread 2 sub 1 stopped", "{rows:?}");

        // Nothing is stored for the sub-agent after its run's end.
        tasks::quiet(&self.harness, &self.session).await;
        let stored = self.stored();
        let later = stored[end_at + 1..]
            .iter()
            .filter(|entry| entry.agent() == Some(AgentId::Sub(1)));
        assert_eq!(later.count(), 0, "entries after the run's end");
        run_end(&stored, 1);
        result_of(&stored, "call-run");
        assert!(self.requests.try_recv().is_err(), "the model was asked");
        report
    }
}

fn is_end(entry: &LogEntry) -> bool {
    matches!(entry.entry, LogEntryKind::SubAgentEnd { .. })
}

/// A cell starts a foreground sub-agent and yields, and the main agent's
/// turn ends. The cell's call still owns the run, so the end of the turn
/// leaves it alone: it goes on, ends with its own report, and that report
/// reaches the cell. The run has one end record, and its tool call has
/// one result.
#[tokio::test]
async fn a_run_a_yielded_cell_owns_outlives_the_turn_that_opened_the_cell() {
    let mut delegated = delegated(true).await;
    delegated.assert_child_untouched().await;

    std::fs::write(&delegated.gate, "").unwrap();
    let report = finalized_text_message("the sub found nothing");
    next(&mut delegated.requests).await.answer(report);
    delegated.run_ended().await;
    let stored = delegated.stored();
    let (_, conclusion, report) = run_end(&stored, 1);
    assert_eq!(conclusion, SubAgentConclusion::Completed);
    assert_eq!(report, "the sub found nothing");
    assert_eq!(open_calls(&stored, AgentId::Sub(1)), Vec::<String>::new());
    let (_, ran) = result_of(&stored, "call-run");
    assert!(ran.contains("ran"), "{ran}");
    let rows = threads(&delegated.harness, &delegated.session);
    assert_eq!(rows[1], "thread 2 sub 1 idle", "{rows:?}");

    // The main agent collects the cell, which holds the report.
    let (_, opened) = result_of(&stored, "call-exec");
    let cell = opened.split("cell ID ").nth(1).expect("the cell's id");
    let cell: String = cell
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect();
    let (harness, session) = (&delegated.harness, &delegated.session);
    harness.prompt(session, "collect it").await;
    let wait = serde_json::json!({"cell_id": cell});
    let collect = calling("collecting", "call-wait", "wait", wait);
    next(&mut delegated.requests).await.answer(collect);
    // The next inference is asked once the cell's result is stored.
    let done = finalized_text_message("done");
    next(&mut delegated.requests).await.answer(done);
    let stored = delegated.stored();
    let (_, collected) = result_of(&stored, "call-wait");
    assert!(collected.contains("the sub found nothing"), "{collected}");
    run_end(&stored, 1);
    result_of(&stored, "call-run");
    delegated.harness.host.shutdown().await;
}

/// The user stops the task of a yielded cell while the sub-agent the cell
/// delegated to runs and the main agent is idle. The stop reaches the
/// sub-agent through the cell's call, and the run ends once.
#[tokio::test]
async fn stopping_a_cell_ends_the_run_it_owns_once() {
    let mut delegated = delegated(true).await;
    delegated.assert_child_untouched().await;

    delegated.stop_cell().await;
    let report = delegated.assert_child_ended_failed().await;
    assert!(report.contains("cancelled by user"), "{report}");
    delegated.harness.host.shutdown().await;
}

/// The user cancels the main agent's turn while a cell's nested `agent`
/// call runs, with the turn still inside the cell's `exec` call. The
/// cancel ends the cell, which ends the sub-agent through its call. Both
/// threads are left as a cancel leaves them.
#[tokio::test]
async fn a_cancel_ends_the_run_of_a_cell_inside_its_exec_call() {
    let mut delegated = delegated(false).await;
    delegated.assert_child_untouched().await;
    let open = open_calls(&delegated.stored(), AgentId::Main);
    assert_eq!(open, ["call-exec"], "the turn is inside its exec call");

    let cancel = Command::Cancel {
        agent: AgentId::Main,
    };
    command(&delegated.harness, &delegated.session, cancel).await;
    delegated.client.pump_until_idle().await;
    let report = delegated.assert_child_ended_failed().await;
    assert!(report.contains("cancelled by user"), "{report}");
    let stored = delegated.stored();
    assert_eq!(open_calls(&stored, AgentId::Main), Vec::<String>::new());
    result_of(&stored, "call-exec");
    let rows = threads(&delegated.harness, &delegated.session);
    assert_eq!(rows[0], "thread 1 main - stopped", "{rows:?}");
    delegated.harness.host.shutdown().await;
}

/// A cell's nested `agent` call that ends without ending its run, here by
/// a panic, leaves the run to the host while the main agent is idle. The
/// host closes it when the cell's task ends: the run gets its one end
/// record and the sub-agent is stored as stopped and built again when it
/// is next used.
#[tokio::test]
async fn a_run_a_cells_call_dropped_is_closed_when_the_cell_ends() {
    let mut delegated = delegated(true).await;

    // The sub-agent's next inference panics inside the cell's call.
    delegated.panic_next.store(true, Ordering::SeqCst);
    std::fs::write(&delegated.gate, "").unwrap();
    let panic_next = Arc::clone(&delegated.panic_next);
    eventually("the call to panic", || !panic_next.load(Ordering::SeqCst)).await;

    delegated.stop_cell().await;
    let report = delegated.assert_child_ended_failed().await;
    assert!(report.contains("sub-agent interrupted"), "{report}");
    let handles = delegated.harness.host.local_handles(&delegated.session);
    let handles = handles.await.unwrap();
    assert!(handles.registry.ids().is_empty(), "built again when used");
    drop(handles);
    delegated.harness.host.shutdown().await;
}

/// The cell cannot be recovered, but its assignment can. Continue waits for
/// the child and delivers its report before the parent's first inference.
#[tokio::test]
async fn continue_after_restart_keeps_a_lost_cells_assignment() {
    for yields in [false, true] {
        let delegated = delegated(yields).await;
        let session = &delegated.session;
        delegated.harness.host.shutdown().await;
        eventually("foreground command to stop", || {
            !process_running(delegated.pid)
        })
        .await;
        let (revived, mut requests) = super::interruptions::held_over(&delegated.harness);
        let handles = revived.host.local_handles(session).await.unwrap();
        assert_eq!(
            handles.journal.turn(AgentId::Sub(1)),
            TurnState::Interrupted
        );
        assert!(!entries(&revived, session).iter().any(is_end));
        assert!(requests.try_recv().is_err(), "open must not infer");
        let mut client = Client::attach(&revived.host, session).await;
        command(&revived, session, Command::Continue).await;
        let child = next(&mut requests).await;
        assert!(said(&child).contains(&TASK.to_owned()));
        let context = serde_json::to_string(&child.context.messages).unwrap();
        assert!(
            context.contains("Previous session was interrupted"),
            "{context}"
        );
        assert!(requests.try_recv().is_err(), "parent must await the report");
        child.answer(finalized_text_message("recovered child report"));
        let parent = next(&mut requests).await;
        let context = serde_json::to_string(&parent.context.messages).unwrap();
        assert!(context.contains("recovered child report"), "{context}");
        assert!(!context.contains("Sub-agent 1 was interrupted before it reported"));
        parent.answer(finalized_text_message("parent used the report"));
        client.pump_until_idle().await;
        let (_, conclusion, report) = run_end(&entries(&revived, session), 1);
        assert_eq!(conclusion, SubAgentConclusion::Completed);
        assert_eq!(report, "recovered child report");
        assert_eq!(
            entries(&revived, session)
                .iter()
                .filter(|e| is_end(e))
                .count(),
            1
        );
        revived.host.shutdown().await;
        let (again, mut requests) = super::interruptions::held_over(&revived);
        again.host.local_handles(session).await.unwrap();
        assert!(
            again
                .host
                .command(session, Command::Continue)
                .await
                .is_err()
        );
        assert!(
            requests.try_recv().is_err(),
            "a finished run cannot be continued again"
        );
        again.host.shutdown().await;
    }
}

/// Cancelling the child's turn keeps its recovered assignment and parent
/// waiting. Another restart must not promote that explicit stop to Continue.
#[tokio::test]
async fn a_stopped_restored_child_stays_assigned_until_killed() {
    let delegated = delegated(false).await;
    let session = &delegated.session;
    delegated.harness.host.shutdown().await;
    let (revived, mut requests) = super::interruptions::held_over(&delegated.harness);
    let mut client = Client::attach(&revived.host, session).await;
    command(&revived, session, Command::Continue).await;
    let _child = next(&mut requests).await;
    command(
        &revived,
        session,
        Command::Cancel {
            agent: AgentId::Sub(1),
        },
    )
    .await;
    frames_until(
        &mut client.stream,
        "child stopped while main waits",
        |frame| {
            matches!(frame, Frame::State { sub_agents, .. }
            if !sub_agents.running.contains(&1) && sub_agents.assigned.contains(&1))
        },
    )
    .await;
    assert!(requests.try_recv().is_err());
    revived.host.shutdown().await;
    let (again, mut requests) = super::interruptions::held_over(&revived);
    let handles = again.host.local_handles(session).await.unwrap();
    assert_eq!(handles.journal.turn(AgentId::Sub(1)), TurnState::Stopped);
    let mut client = Client::attach(&again.host, session).await;
    command(&again, session, Command::Continue).await;
    assert!(requests.try_recv().is_err());
    command(
        &again,
        session,
        Command::KillAgent {
            agent: AgentId::Sub(1),
        },
    )
    .await;
    let parent = next(&mut requests).await;
    let context = serde_json::to_string(&parent.context.messages).unwrap();
    assert!(
        context.contains("assignment cancelled by user"),
        "{context}"
    );
    parent.answer(finalized_text_message("child was stopped"));
    client.pump_until_idle().await;
    let (_, conclusion, _) = run_end(&entries(&again, session), 1);
    assert_eq!(conclusion, SubAgentConclusion::Failed);
    again.host.shutdown().await;
}

#[tokio::test]
async fn cancelling_a_restored_parent_ends_its_assignments_before_it_stops() {
    let delegated = delegated(false).await;
    let session = &delegated.session;
    delegated.harness.host.shutdown().await;
    let (revived, mut requests) = super::interruptions::held_over(&delegated.harness);
    let mut client = Client::attach(&revived.host, session).await;
    command(&revived, session, Command::Continue).await;
    let _child = next(&mut requests).await;
    command(
        &revived,
        session,
        Command::Cancel {
            agent: AgentId::Main,
        },
    )
    .await;
    client.pump_until_idle().await;
    let (_, conclusion, report) = run_end(&entries(&revived, session), 1);
    assert_eq!(conclusion, SubAgentConclusion::Failed);
    assert!(report.contains("cancelled by user"), "{report}");
    let handles = revived.host.local_handles(session).await.unwrap();
    assert_eq!(handles.journal.turn(AgentId::Main), TurnState::Stopped);
    assert_eq!(handles.journal.turn(AgentId::Sub(1)), TurnState::Stopped);
    assert!(handles.registry.assignment(1).is_none());
    assert!(
        requests.try_recv().is_err(),
        "cancel must not run the parent model"
    );
    revived.host.shutdown().await;
    let (again, mut requests) = super::interruptions::held_over(&revived);
    let mut client = Client::attach(&again.host, session).await;
    command(&again, session, Command::Continue).await;
    let parent = next(&mut requests).await;
    assert_ne!(
        parent.cache_key,
        Some(format!("{session}:sub:1")),
        "Continue resumes Main, not the killed child"
    );
    parent.answer(finalized_text_message("continued after cancellation"));
    client.pump_until_idle().await;
    assert!(requests.try_recv().is_err());
    again.host.shutdown().await;
}

#[tokio::test]
async fn a_prompt_to_a_waiting_parent_is_accepted_before_the_child_continues() {
    let delegated = delegated(false).await;
    let session = &delegated.session;
    delegated.harness.host.shutdown().await;
    let (revived, mut requests) = super::interruptions::held_over(&delegated.harness);
    let mut client = Client::attach(&revived.host, session).await;
    // Acceptance cannot wait for the child's report: the same driver must
    // remain free to accept Continue (or a prompt/kill aimed at the child).
    revived.prompt(session, "use the existing assignment").await;
    assert!(requests.try_recv().is_err());
    command(&revived, session, Command::Continue).await;
    let child = next(&mut requests).await;
    assert!(said(&child).contains(&TASK.to_owned()));
    child.answer(finalized_text_message("existing assignment report"));
    let parent = next(&mut requests).await;
    let said = said(&parent);
    assert!(said.contains(&"use the existing assignment".to_owned()));
    assert!(
        said.iter()
            .any(|text| text.contains("existing assignment report"))
    );
    parent.answer(finalized_text_message("used it"));
    client.pump_until_idle().await;
    revived.host.shutdown().await;
}

/// A yielded cell can spawn after later parent turns. It retains the context
/// of its original exec response, not the current runner's refreshed context.
#[tokio::test]
async fn yielded_cell_inherits_its_original_spawning_context() {
    let (harness, mut requests, _) = held_in_code_mode();
    let session = harness.create().await;
    let handles = harness.host.local_handles(&session).await.unwrap();
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    handles.agent.lock().await.set_before_tool_call(Some({
        let entered = Arc::clone(&entered);
        let release = Arc::clone(&release);
        Arc::new(move |call, args| {
            let entered = Arc::clone(&entered);
            let release = Arc::clone(&release);
            Box::pin(async move {
                if call.tool_name == "read_file" {
                    entered.notify_one();
                    release.notified().await;
                }
                aj_agent::hooks::BeforeToolCallOutcome::Proceed { args }
            })
        })
    }));
    let path = harness._dir.path().join("evidence.txt");
    std::fs::write(&path, "Evidence.").unwrap();
    let mut client = Client::attach(&harness.host, &session).await;
    harness
        .prompt(&session, "Original constraint: keep the schema.")
        .await;
    next(&mut requests).await.answer(exec("original-exec", &format!(
        "yield_control(); await tools.read_file({{path: {}}}); text(await tools.agent({{task: 'Check retries.'}}));",
        serde_json::to_string(&path).unwrap()
    )));
    bounded("nested tool entered", entered.notified()).await;
    next(&mut requests)
        .await
        .answer(finalized_text_message("Waiting for the cell."));
    client.pump_until_idle().await;
    harness
        .prompt(
            &session,
            "Later parent context must not enter that snapshot.",
        )
        .await;
    next(&mut requests)
        .await
        .answer(finalized_text_message("Later parent answer."));
    client.pump_until_idle().await;
    release.notify_one();
    let child = next(&mut requests).await;
    assert_eq!(child.cache_key, Some(format!("{session}:sub:1")));
    let text = said(&child).join("\n");
    assert!(text.contains("Original constraint"));
    assert!(!text.contains("Later parent"), "{text}");
    assert!(
        child
            .context
            .messages
            .iter()
            .any(|message| matches!(message,
        aj_models::types::Message::Assistant(assistant) if assistant.content.iter().any(|content|
            matches!(content, AssistantContent::ToolCall(call) if call.id == "original-exec"))))
    );
    child.answer(finalized_text_message("Checked."));
    frames_until(&mut client.stream, "child completed", |frame| {
        matches!(frame,
        Frame::Event { event, .. } if matches!(event.known(),
            Some(AgentEvent::AgentEnd { agent_id: AgentId::Sub(1), .. })))
    })
    .await;
    harness.host.shutdown().await;
}

#[tokio::test]
async fn code_mode_advertises_and_uses_each_models_delegation_default() {
    let registry = aj_models::registry::ModelRegistry::load(None);
    for (id, inherit) in [("gpt-6.2-sol", true), ("gpt-5.6-luna", false)] {
        let (harness, mut requests, _) = held_in_code_mode();
        let session = harness.create().await;
        let model = registry.get("openai-codex", id).unwrap().clone();
        assert_eq!(model.inherit_parent_context, inherit);
        let handles = harness.host.local_handles(&session).await.unwrap();
        {
            let mut run = handles.run_config.lock().unwrap();
            run.main.model_key = (model.provider.clone(), model.id.clone());
            run.main.model_info = Arc::new(model);
        }
        let mut client = Client::attach(&harness.host, &session).await;
        harness
            .prompt(&session, "The parent-only constraint.")
            .await;
        let parent = next(&mut requests).await;
        assert!(parent.context.tools.iter().any(|tool| tool.name == "exec"));
        parent.answer(exec("spawn-with-default", "text(ALL_TOOLS.find(t => t.name === 'agent').description); text(await tools.agent({task: 'Check retries.'}));"));
        let child = next(&mut requests).await;
        assert_eq!(
            said(&child).contains(&"The parent-only constraint.".to_owned()),
            inherit
        );
        child.answer(finalized_text_message("Checked."));
        let parent = next(&mut requests).await;
        let default = if inherit { "all" } else { "none" };
        assert!(
            serde_json::to_string(&parent.context.messages)
                .unwrap()
                .contains(&format!("Defaults to `{default}`."))
        );
        parent.answer(finalized_text_message("Done."));
        client.pump_until_idle().await;
        harness.host.shutdown().await;
    }
}

#[tokio::test]
async fn inherited_child_can_collect_its_own_code_mode_cell() {
    let (harness, mut requests, _) = held_in_code_mode();
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "Delegate a check.").await;
    next(&mut requests).await.answer(exec(
        "parent-exec",
        "text(await tools.agent({task:'Run a cell.'}));",
    ));
    next(&mut requests).await.answer(exec(
        "child-exec",
        "yield_control(); text('child cell result');",
    ));
    let child = next(&mut requests).await;
    assert_eq!(child.cache_key, Some(format!("{session}:sub:1")));
    let (_, opened) = result_of(&entries(&harness, &session), "child-exec");
    let cell = opened.split("cell ID ").nth(1).expect("yielded child cell");
    let cell: String = cell
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect();
    child.answer(calling(
        "collect",
        "child-wait",
        "wait",
        serde_json::json!({"cell_id":cell}),
    ));
    let child = next(&mut requests).await;
    let collected = child
        .context
        .messages
        .iter()
        .find_map(|message| match message {
            aj_models::types::Message::ToolResult(result) if result.tool_name == "wait" => {
                Some(result)
            }
            _ => None,
        })
        .expect("native cell wait result");
    assert!(!collected.is_error);
    assert!(
        serde_json::to_string(collected)
            .unwrap()
            .contains("child cell result")
    );
    child.answer(finalized_text_message("Collected."));
    let mut parent_answers = 0;
    let mut child_notices = 0;
    bounded("cell completion and parent report", async {
        loop {
            tokio::select! {
                _ = client.pump_until_idle() => break,
                request = requests.recv() => {
                    let request = request.expect("provider request");
                    if request.cache_key == Some(format!("{session}:sub:1")) {
                        // Cell completion can arrive after the reporting turn,
                        // causing a separate child turn to consume its notice.
                        child_notices += 1;
                        assert_eq!(child_notices, 1);
                        let messages = serde_json::to_string(&request.context.messages).unwrap();
                        assert!(messages.contains(&format!("Code Mode cell {cell} completed.")), "{messages}");
                    } else {
                        assert_eq!(request.cache_key.as_deref(), Some(session.as_str()));
                        parent_answers += 1;
                        assert_eq!(parent_answers, 1);
                    }
                    request.answer(finalized_text_message("Done."));
                }
            }
        }
    }).await;
    assert_eq!(parent_answers, 1);
    harness.host.shutdown().await;
}
