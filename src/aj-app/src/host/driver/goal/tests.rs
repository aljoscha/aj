use super::*;
use crate::host::{Command, CommandOutcome, HostSetup, Request, SessionHost};
use crate::session_setup::RunConfigDefaults;
use crate::settings::ConfigLayers;
use crate::test_support::{finalized_text_message, scripted_run_config};
use aj_models::types::{AssistantMessage, StopReason, ToolCall, UserContent};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::oneshot;

fn host(dir: &tempfile::TempDir, responses: Vec<AssistantMessage>) -> SessionHost {
    SessionHost::new(HostSetup {
        config: Arc::new(Mutex::new(aj_conf::Config::default())),
        layers: Arc::new(Mutex::new(ConfigLayers {
            user: aj_conf::Config::default(),
            project: Default::default(),
            project_path: None,
            writes: Default::default(),
        })),
        catalog: Arc::new(Vec::new()),
        defaults: RunConfigDefaults::fixed(scripted_run_config(responses).lock().unwrap().clone()),
        restore: None,
        persistence: aj_session::ProjectSessions::new(dir.path().join("sessions")),
        auth: aj_models::auth::AuthStorage::new(dir.path().join("auth.json")),
        working_directory: dir.path().to_path_buf(),
        name: None,
        idle_grace: None,
        live_capacity: None,
        list_coalesce: None,
    })
    .unwrap()
}

/// The driver counts a goal's usage from the entries as they are
/// committed, and the log sums it from the store when a session is opened.
/// Both come to the same tokens and the same time over one stored session,
/// which holds every kind of entry the rule tells apart: an earlier goal,
/// a paused stretch, a sub-agent's run, and what follows the completion.
#[test]
fn the_driver_counts_what_the_log_sums() {
    use aj_agent::message::AgentMessage;
    use aj_models::types::{ToolResultMessage, Usage, UserMessage};
    use aj_session::SessionLog;

    let dir = tempfile::TempDir::new().unwrap();
    let sessions = aj_session::ProjectSessions::new(dir.path().join("sessions"));
    let mut log = SessionLog::create(&sessions).unwrap();
    let goal = |id: &str, status| GoalRecord {
        id: id.into(),
        objective: "work".into(),
        status,
        token_budget: None,
    };
    let record = |id: &str, status| LogEntryKind::GoalChange {
        goal: Some(goal(id, status)),
    };
    let message = |message| LogEntryKind::Message { message };
    let response = |spent: u64, stop_reason| {
        let mut response = finalized_text_message("r");
        response.stop_reason = stop_reason;
        response.usage = Usage {
            input: spent,
            cache_write: 1,
            output: 1,
            cache_read: 100,
            ..Usage::default()
        };
        message(AgentMessage::wire(Message::Assistant(response)))
    };
    let said = |spent| response(spent, StopReason::Stop);
    let prompt = || message(AgentMessage::wire(Message::User(UserMessage::text("p"))));
    let result = || {
        let result = ToolResultMessage::text("c", "bash", "ok", false);
        message(AgentMessage::wire(Message::ToolResult(result)))
    };
    let context = || message(AgentMessage::internal_context("goal state".into()));
    let notification = || {
        let notice = aj_agent::tool::TaskNotice {
            owner: AgentId::Main,
            task_id: 1,
            kind: aj_agent::tool::TaskKind::Bash {
                command: "make".into(),
            },
            label: "make".into(),
            status: aj_agent::tool::TaskStatus::Exited(Some(0)),
            body: "done".into(),
        };
        message(notice.to_message())
    };
    let stored_code = || LogEntryKind::CodeModeStore {
        writes: [("key".to_string(), serde_json::json!(1))].into(),
    };
    let model = || LogEntryKind::ModelChange {
        provider: "anthropic".into(),
        model_id: "claude-x".into(),
        context_window: 0,
    };
    let settings = aj_agent::events::AgentSettings {
        context_window: 0,
        provider: "anthropic".into(),
        model_id: "claude-x".into(),
        thinking: "high".into(),
        thinking_display: String::new(),
        speed: "fast".into(),
        verbosity: "high".into(),
    };
    let (main, sub) = (AgentId::Main, AgentId::Sub(1));

    log.set_system_prompt("p".into()).unwrap();
    let kept = log.append(main, prompt()).unwrap().id;
    log.append(main, record("earlier", GoalStatus::Active))
        .unwrap();
    log.append(main, said(1000)).unwrap();
    log.append(main, record("g", GoalStatus::Active)).unwrap();
    let spawning = log.append(main, said(5)).unwrap().id;
    log.append_subagent_spawn(1, spawning, "task", "agent", None, false, &settings, false)
        .unwrap();
    log.append(sub, prompt()).unwrap();
    log.append(sub, said(8)).unwrap();
    log.append(main, result()).unwrap();
    log.append(main, context()).unwrap();
    log.append(main, prompt()).unwrap();
    log.append(main, said(2)).unwrap();
    log.append(main, stored_code()).unwrap();
    log.append(main, result()).unwrap();
    log.append(main, model()).unwrap();
    log.append(main, context()).unwrap();
    log.append(main, notification()).unwrap();
    log.append(main, said(3)).unwrap();
    log.append(main, record("g", GoalStatus::Active)).unwrap();
    let spent = Usage {
        input: 4,
        ..Usage::default()
    };
    log.append_compaction(main, "s".into(), kept, vec![], 9, None, None, spent)
        .unwrap();
    log.append(main, record("g", GoalStatus::Paused)).unwrap();
    log.append(main, said(50)).unwrap();
    log.append(main, record("g", GoalStatus::Active)).unwrap();
    log.append(main, response(6, StopReason::Error)).unwrap();
    log.append(main, record("g", GoalStatus::Complete)).unwrap();
    log.append(main, said(70)).unwrap();

    let summed = log.goal_usage().unwrap();
    assert_eq!(summed.tokens, (5 + 8 + 2 + 3 + 6) + 2 * 5 + 4);
    assert!(
        summed.time > Duration::ZERO,
        "the entries are stamped apart, so the times compared are not both nothing"
    );

    let mut run = GoalRun::new(None);
    for entry in log.all().entries_in_order() {
        run.count(entry);
    }
    assert_eq!(run.counted.goal.as_deref(), Some("g"));
    assert_eq!(
        (run.counted.tokens, run.counted.time),
        (summed.tokens, summed.time)
    );
}

#[tokio::test]
async fn queued_goal_mutations_cannot_undo_the_users_clear_or_cancel() {
    for clear in [true, false] {
        let dir = tempfile::TempDir::new().unwrap();
        let mut response = finalized_text_message("updating goal");
        response.stop_reason = StopReason::ToolUse;
        response.content.push(AssistantContent::ToolCall(ToolCall {
            is_raw: false,
            id: "goal-tool".into(),
            name: if clear { "create_goal" } else { "update_goal" }.into(),
            arguments: if clear {
                serde_json::json!({"objective":"old request"})
            } else {
                serde_json::json!({"status":"complete"})
            },
        }));
        let mut responses = vec![response];
        if clear {
            responses.push(finalized_text_message("turn finished without cancelling"));
        }
        let host = host(&dir, responses);
        let id = host.create().await.unwrap();
        let session = Arc::clone(
            &host
                .inner
                .sessions
                .lock()
                .await
                .get(&id)
                .unwrap()
                .initial
                .session,
        );
        let weak = Arc::downgrade(&session);
        let inference_session = std::sync::Weak::clone(&weak);
        let submitted = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let observed = Arc::clone(&submitted);
        // Exercise the real tool/turn token and driver queue. Admit the
        // user's interruption immediately ahead of that tool's request.
        session.core.agent.lock().await.set_goal_control(
            Arc::new(move |action, cancel, revision| {
                let session = weak.upgrade().unwrap();
                let observed = Arc::clone(&observed);
                Box::pin(async move {
                    let (reply, user_result) = oneshot::channel();
                    assert!(session.send(Request::Command {
                        command: if clear {
                            Command::Goal(GoalAction::Clear.into())
                        } else {
                            Command::Cancel {
                                agent: AgentId::Main,
                            }
                        },
                        reply,
                    }));
                    let (reply, result) = oneshot::channel();
                    assert!(session.send(Request::GoalTool {
                        action,
                        cancel,
                        revision,
                        reply
                    }));
                    observed.store(true, std::sync::atomic::Ordering::Release);
                    let _ = user_result.await;
                    result.await.unwrap_or(Err(GoalError::Unsupported))
                })
            }),
            Arc::new(move |cancel| {
                let session = inference_session.upgrade().unwrap();
                Box::pin(async move {
                    let (reply, result) = oneshot::channel();
                    assert!(session.send(Request::GoalInference { cancel, reply }));
                    result.await.unwrap_or(Err(GoalError::Unsupported))
                })
            }),
        );
        let start = if clear {
            Command::Prompt {
                agent: AgentId::Main,
                content: vec![UserContent::text("set a goal")],
            }
        } else {
            Command::Goal(
                GoalAction::Create {
                    objective: "keep working".into(),
                    token_budget: None,
                }
                .into(),
            )
        };
        host.command(&id, start).await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let outcome = host
                    .command(&id, Command::Goal(GoalAction::Get.into()))
                    .await
                    .unwrap();
                if submitted.load(std::sync::atomic::Ordering::Acquire) && !session.status().working
                {
                    match outcome {
                        CommandOutcome::Goal(None) if clear => break,
                        CommandOutcome::Goal(Some(goal))
                            if !clear && goal.status == GoalStatus::Paused =>
                        {
                            break;
                        }
                        other => panic!("cancelled tool mutated goal: {other:?}"),
                    }
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        if clear {
            assert_eq!(
                session
                    .core
                    .agent
                    .lock()
                    .await
                    .last_assistant()
                    .unwrap()
                    .stop_reason,
                StopReason::Stop
            );
        }
        host.shutdown().await;
    }
}
