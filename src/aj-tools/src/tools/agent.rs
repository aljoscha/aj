//! `agent` builtin — spawns a sub-agent to perform a focused task and
//! returns its final report.
//!
//! Implements [`aj_agent::tool::ToolDefinition`]. Returns a
//! [`ToolOutcome`] with
//! [`ToolDetails::SubAgentReport`] so the renderer / persistence
//! listener gets the structured triple `(agent_id, task, report)`
//! that the closed-enum design promises. The sub-agent's
//! final assistant text is also surfaced as `content` so the parent
//! model sees the report on the wire.
//!
//! The tool delegates to [`ToolContext::spawn_agent`], which stores the
//! start and the end of the run with the session and allocates a fresh
//! [`crate::events::AgentId::Sub`] id. That
//! id is surfaced through [`SpawnedAgent`] so the listener can route
//! nested transcripts under the parent's tool-execution component.
//!
//! Errors from the spawned agent (model failures, tool errors that
//! bubble up to its agent loop, etc.) propagate as `Err`; the agent
//! runtime catches them and synthesizes a generic error tool_result
//! with `is_error: true`.
//!
//! Execution mode stays at the trait default ([`Parallel`]), so
//! several `agent` calls in one assistant message run concurrently:
//! the runtime groups contiguous `Parallel` tool calls and drives them
//! together. Each spawn gets its own sub-agent with its own bus
//! framing, but concurrent agents share one working directory and
//! filesystem with no isolation or locking. The description warns the
//! model to scope parallel agents' work accordingly.
//!
//! [`Parallel`]: aj_agent::tool::ExecutionMode::Parallel

use aj_agent::events::SubAgentConclusion;
use aj_agent::tool::{
    SpawnMode, SpawnResult, ToolContext, ToolDefinition, ToolDetails, ToolOutcome,
};
use aj_models::types::UserContent;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

const DESCRIPTION: &str = r#"
Give a sub-agent a bounded research, analysis, or implementation task and receive
its final report. Each call creates a new sub-agent. It inherits your model,
system instructions, and tools except agent and oracle, but cannot see your
conversation or another sub-agent's report. Include any decisions and previous
findings the assignment depends on. It shares your working directory and can
edit files and run commands. The user can steer or continue it from its view,
but this tool cannot message or resume an existing sub-agent.

Do not use it for a known file read, an exact text search, a localized edit, or
routine reassurance about your own work. Use direct tools for those.

Say whether the task is researching, coding, or verifying. Request files changed
or inspected, checks run, and blockers, plus any exact quotes, numbers, paths,
or URLs you need.

Set run_in_background: true to keep working while the sub-agent runs: the call
returns immediately with a task id, and the sub-agent's report is delivered to
you as a task notification when it finishes. You do not need to wait for it,
keep working and the notice reaches you. Never wait by sleeping in the
foreground: no notice can arrive while a foreground command is running, so
sleeping only delays the report by the length of the sleep.

Parallel agents share your filesystem. When you launch several agents at once
(several agent calls in one message, or multiple background agents), they run
concurrently against the same working directory, with no isolation or locking
between them.
"#;

#[derive(Debug, Clone)]
pub struct AgentTool;

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct AgentInput {
    /// A self-contained assignment with the goal, scope, relevant context,
    /// constraints, verification, and expected evidence in the final report.
    /// The sub-agent does not see the parent conversation.
    pub task: String,

    /// Optional description of the task that can be displayed to the user while
    /// the sub-agent is working. If not provided, a generic description will be
    /// used.
    pub description: Option<String>,

    /// Run the sub-agent in the background. The call returns immediately with
    /// a task id, and the report arrives as a task notification when the run
    /// finishes.
    #[serde(default)]
    pub run_in_background: bool,
}

impl ToolDefinition for AgentTool {
    type Input = AgentInput;

    fn name(&self) -> &'static str {
        "agent"
    }

    fn runs_child_agent(&self) -> bool {
        true
    }

    fn description(&self) -> &'static str {
        DESCRIPTION
    }

    async fn execute(
        &self,
        ctx: &mut dyn ToolContext,
        input: Self::Input,
    ) -> Result<ToolOutcome, aj_agent::BoxError> {
        // The sub-agent's id is allocated inside `spawn_agent`; we
        // need it for the structured `SubAgentReport` payload below.
        // Bubble the error up if the spawn fails — the agent runtime
        // catches it and synthesizes a generic error tool_result so
        // the model still sees the failure.
        let task = input.task.clone();
        let mode = if input.run_in_background {
            SpawnMode::Background
        } else {
            SpawnMode::Blocking
        };
        let result = ctx.spawn_agent(task.clone(), mode).await?;
        Ok(spawn_outcome(task, result))
    }
}

/// Deliver configured and ordinary children through the same report contract.
pub(super) fn spawn_outcome(task: String, result: SpawnResult) -> ToolOutcome {
    match result {
        SpawnResult::Completed(spawned) => {
            // Preserve partial reports, but label them so the parent does not
            // mistake cancellation or truncation for a completed assignment.
            let content = aj_agent::delivered_report(spawned.conclusion, &spawned.report);
            ToolOutcome {
                structured_content: None,
                content: vec![UserContent::text(content)],
                details: ToolDetails::SubAgentReport {
                    agent_id: spawned.agent_id,
                    task,
                    report: spawned.report,
                },
                is_error: spawned.conclusion != SubAgentConclusion::Completed,
            }
        }
        // A background spawn needs no rich details variant: the
        // run's spawn entry already shows as the transcript
        // box, and the report reaches the transcript through the
        // task notification.
        SpawnResult::Started { agent_id, task_id } => {
            let summary = format!("agent {agent_id} started in background (task #{task_id})");
            let wire = format!(
                "{summary}. You will be notified when it completes and \
             delivers its report."
            );
            ToolOutcome {
                structured_content: None,
                content: vec![UserContent::text(wire)],
                details: ToolDetails::Text {
                    summary,
                    body: String::new(),
                },
                is_error: false,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aj_agent::TaskRegistry;
    use aj_agent::events::AgentId;
    use aj_agent::tool::{SpawnedAgent, StartedTask, TaskKind, TaskOutputSource};
    use std::path::PathBuf;
    use std::pin::Pin;
    use std::sync::Arc;
    use tokio_util::sync::CancellationToken;

    /// A `ToolContext` that records the task and mode it was asked to
    /// spawn and returns a canned [`SpawnResult`]. Pure unit-test
    /// plumbing — none of the production code paths reach these
    /// methods.
    struct StubSpawnContext {
        last_task: Option<String>,
        last_mode: Option<SpawnMode>,
        response: SpawnResult,
        tasks: crate::testing::DummyToolContext,
    }

    impl ToolContext for StubSpawnContext {
        fn working_directory(&self) -> PathBuf {
            PathBuf::from("/tmp")
        }

        fn spawn_agent<'a>(
            &'a mut self,
            task: String,
            mode: SpawnMode,
        ) -> Pin<
            Box<
                dyn std::future::Future<Output = Result<SpawnResult, aj_agent::BoxError>>
                    + Send
                    + 'a,
            >,
        > {
            self.last_task = Some(task);
            self.last_mode = Some(mode);
            let response = self.response.clone();
            Box::pin(async move { Ok(response) })
        }

        fn emit_update<'a>(
            &'a mut self,
            _partial: ToolDetails,
        ) -> Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
            Box::pin(async {})
        }

        fn cancellation(&self) -> CancellationToken {
            CancellationToken::new()
        }

        fn task_registry(&self) -> TaskRegistry {
            self.tasks.task_registry()
        }

        fn agent_id(&self) -> AgentId {
            self.tasks.agent_id()
        }

        fn start_background_task(
            &mut self,
            kind: TaskKind,
            label: String,
            output: Arc<dyn TaskOutputSource>,
        ) -> Result<StartedTask, aj_agent::BoxError> {
            self.tasks.start_background_task(kind, label, output)
        }
    }

    #[test]
    fn completed_spawns_preserve_reports_and_flag_incomplete_results() {
        for conclusion in [
            SubAgentConclusion::Completed,
            SubAgentConclusion::Truncated,
            SubAgentConclusion::Failed,
        ] {
            let outcome = spawn_outcome(
                "scan".into(),
                SpawnResult::Completed(SpawnedAgent {
                    agent_id: 7,
                    report: "findings".into(),
                    conclusion,
                }),
            );
            assert_eq!(
                outcome.is_error,
                conclusion != SubAgentConclusion::Completed
            );
            let [UserContent::Text(wire)] = outcome.content.as_slice() else {
                panic!("expected one text block: {:?}", outcome.content);
            };
            if conclusion == SubAgentConclusion::Truncated {
                assert!(wire.text.starts_with("findings"));
                assert!(wire.text.contains("truncated"));
            } else {
                assert_eq!(wire.text, "findings");
            }
            let ToolDetails::SubAgentReport {
                agent_id,
                task,
                report,
            } = outcome.details
            else {
                panic!("expected SubAgentReport");
            };
            assert_eq!(
                (agent_id, task.as_str(), report.as_str()),
                (7, "scan", "findings")
            );
        }
    }

    #[test]
    fn background_spawn_names_both_ids_and_promises_notification() {
        let outcome = spawn_outcome(
            "scan".into(),
            SpawnResult::Started {
                agent_id: 2,
                task_id: 5,
            },
        );
        assert!(!outcome.is_error);
        let [UserContent::Text(wire)] = outcome.content.as_slice() else {
            panic!("expected one text block: {:?}", outcome.content);
        };
        let summary = "agent 2 started in background (task #5)";
        assert!(wire.text.starts_with(summary));
        assert!(wire.text.contains("You will be notified"));
        let ToolDetails::Text {
            summary: actual, ..
        } = outcome.details
        else {
            panic!("expected Text details");
        };
        assert_eq!(actual, summary);
    }

    #[tokio::test]
    async fn execute_forwards_the_task_and_selects_the_spawn_mode() {
        for (background, mode, response) in [
            (
                false,
                SpawnMode::Blocking,
                SpawnResult::Completed(SpawnedAgent {
                    agent_id: 7,
                    report: "findings".into(),
                    conclusion: SubAgentConclusion::Completed,
                }),
            ),
            (
                true,
                SpawnMode::Background,
                SpawnResult::Started {
                    agent_id: 2,
                    task_id: 5,
                },
            ),
        ] {
            let mut ctx = StubSpawnContext {
                last_task: None,
                last_mode: None,
                response,
                tasks: Default::default(),
            };
            let outcome = AgentTool
                .execute(
                    &mut ctx,
                    AgentInput {
                        task: "scan the codebase".into(),
                        description: None,
                        run_in_background: background,
                    },
                )
                .await
                .unwrap();
            assert_eq!(ctx.last_task.as_deref(), Some("scan the codebase"));
            assert_eq!(ctx.last_mode, Some(mode));
            assert!(!outcome.is_error);
            assert!(matches!(
                (background, outcome.details),
                (true, ToolDetails::Text { .. }) | (false, ToolDetails::SubAgentReport { .. })
            ));
        }
    }

    #[tokio::test]
    async fn spawn_failure_bubbles_up_as_error() {
        let error = AgentTool
            .execute(
                &mut crate::testing::DummyToolContext::default(),
                AgentInput {
                    task: "scan".into(),
                    description: None,
                    run_in_background: false,
                },
            )
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("spawn_agent not supported"),
            "{error}"
        );
    }
}
