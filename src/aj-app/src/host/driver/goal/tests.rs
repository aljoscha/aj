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
/// committed, by the rule the log sums them by when a session is opened
/// (`goal_usage_sums_what_is_stored_while_the_goal_is_active` in
/// `aj-session` runs the log over a timeline like this one). An earlier
/// goal, a paused stretch and what follows the completion are outside it,
/// and so is the time an agent waited for a prompt. The time a background
/// task ran until its notification is inside it.
#[test]
fn the_driver_counts_usage_as_the_log_sums_it() {
    use aj_agent::message::AgentMessage;
    use aj_models::types::{ToolResultMessage, Usage, UserMessage};
    use aj_session::LogEntry;

    let goal = |id: &str, status| Goal {
        id: id.into(),
        objective: "work".into(),
        status,
        token_budget: None,
        tokens_used: 0,
        time_used_seconds: 0,
    };
    let start = chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z").unwrap();
    let at = |second: i64, sub: Option<usize>, entry| LogEntry {
        id: second.to_string(),
        parent_id: None,
        timestamp: Some((start + chrono::Duration::seconds(second)).into()),
        thread: if sub.is_some() {
            ThreadKind::Sub
        } else {
            ThreadKind::Main
        },
        agent_id: sub,
        entry,
    };
    let record = |id: &str, status| LogEntryKind::GoalChange {
        goal: Some(goal(id, status)),
    };
    let message = |message| LogEntryKind::Message { message };
    let response = |spent: u64| {
        let mut response = finalized_text_message("r");
        response.usage = Usage {
            input: spent - 2,
            cache_write: 1,
            output: 1,
            cache_read: 100,
            ..Usage::default()
        };
        message(AgentMessage::wire(Message::Assistant(response)))
    };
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

    let mut run = GoalRun::new(Some(goal("g", GoalStatus::Active)));
    for entry in [
        at(1, None, record("earlier", GoalStatus::Active)),
        at(5, None, response(1000)),
        at(10, None, record("g", GoalStatus::Active)),
        // 5 tokens, and 10 seconds since the record.
        at(20, None, response(5)),
        // The sub-agent's prompt, then its 8 tokens in 8 seconds.
        at(22, Some(1), prompt()),
        at(30, Some(1), response(8)),
        // The agents waited for this prompt. The context a host stores
        // ahead of it does not hide that.
        at(1000, None, context()),
        at(1000, None, prompt()),
        at(1010, None, response(2)),
        at(1012, None, result()),
        // A background task ran until its notification woke the agent.
        at(3000, None, context()),
        at(3000, None, notification()),
        at(3001, None, response(3)),
        // A record that repeats active is no entry to count from.
        at(3002, None, record("g", GoalStatus::Active)),
        at(3004, None, response(4)),
        at(5000, None, record("g", GoalStatus::Paused)),
        at(5010, None, response(50)),
        at(6000, None, record("g", GoalStatus::Active)),
        at(6004, None, response(6)),
        at(6005, None, record("g", GoalStatus::Complete)),
        at(6010, None, response(70)),
    ] {
        run.count(&entry);
    }
    let counted = run.current.expect("the goal in effect");
    assert_eq!(counted.tokens_used, 5 + 8 + 2 + 3 + 4 + 6);
    let worked = 10 + 8 + 10 + 2 + (3000 - 1012) + 1 + (3004 - 3001) + 4;
    assert_eq!(counted.time_used_seconds, worked);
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
        let session = Arc::clone(&host.inner.sessions.lock().await.get(&id).unwrap().session);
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
