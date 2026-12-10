//! Testing utilities for aj-tools.
//!
//! Provides a no-op [`ToolContext`] implementation so individual
//! tools can be exercised from CLI bins and integration tests
//! without standing up a full agent runtime.

use std::path::PathBuf;
use std::sync::Arc;

use aj_agent::TaskRegistry;
use aj_agent::bus::EventBus;
use aj_agent::events::AgentId;
use aj_agent::store::MemoryStore;
use aj_agent::tool::{
    SpawnMode, SpawnResult, StartedTask, TaskEventSink, TaskKind, TaskOutputSource, ToolContext,
    ToolDetails,
};
use tokio_util::sync::CancellationToken;

use crate::tools::bash::DetachedProcess;

/// No-op [`ToolContext`] for exercising new-shape
/// [`aj_agent::tool::ToolDefinition`] implementations from unit tests.
///
/// `working_directory` defaults to the process's `cwd`; override the
/// public field if a test needs a fixed directory.
/// `spawn_agent` returns an error; `emit_update` discards
/// snapshots; `cancellation` returns a fresh token that never fires.
/// Background tasks register against the (default) `task_registry`,
/// which records them in `commands`, and emit on a bus with no subscribers, owned by `agent_id`, which
/// defaults to [`AgentId::Main`]. Every call is `dummy-call`.
pub struct DummyToolContext {
    /// Working directory returned by [`ToolContext::working_directory`].
    pub working_directory: PathBuf,
    /// Cancellation token surfaced by [`ToolContext::cancellation`].
    pub cancellation: CancellationToken,
    /// Registry surfaced by [`ToolContext::task_registry`] and used
    /// by [`ToolContext::start_background_task`].
    pub task_registry: TaskRegistry,
    /// Bus the task event sinks emit on. Fresh (no subscribers) by
    /// default; tests can subscribe to observe task events.
    pub bus: EventBus,
    /// Identity surfaced by [`ToolContext::agent_id`] and recorded as
    /// the owner of tasks started through this context.
    pub agent_id: AgentId,
    /// The store `task_registry` starts on. Dropping the context kills the
    /// background commands still recorded in it.
    pub commands: RecordedCommands,
}

/// Kills the process group `pid` leads when dropped, so a command a test
/// started ends however the test ends, a panic included. A background
/// command outlives its host by design, so nothing else would end it.
pub struct Reaper(pub u32);

impl Drop for Reaper {
    fn drop(&mut self) {
        // Group 0 is our own and group 1 is the broadcast to everything.
        #[cfg(unix)]
        if let Some(pid) = i32::try_from(self.0).ok().filter(|pid| *pid > 1) {
            use nix::sys::signal::{Signal, killpg};
            let _ = killpg(nix::unistd::Pid::from_raw(pid), Signal::SIGKILL);
        }
    }
}

/// A [`Reaper`] for every background command recorded in the store and not
/// ended when this is dropped. For a test whose task registry records in a
/// [`MemoryStore`]: clones share one store.
#[derive(Default)]
pub struct RecordedCommands(pub MemoryStore);

impl Drop for RecordedCommands {
    fn drop(&mut self) {
        for task in self.0.recorded_tasks() {
            if let Ok(process) = serde_json::from_value::<DetachedProcess>(task.state) {
                drop(Reaper(process.pid));
            }
        }
    }
}

impl DummyToolContext {
    /// Run as `agent_id` instead of the default [`AgentId::Main`], so
    /// tests can exercise ownership scoping across agents.
    pub fn with_agent_id(mut self, agent_id: AgentId) -> Self {
        self.agent_id = agent_id;
        self
    }

    /// A context whose task registry is on `store` instead of `commands`,
    /// for a test that reads what the registry saved or makes a save
    /// fail. Nothing kills the commands such a context leaves running.
    pub fn with_task_store(store: Arc<dyn aj_agent::TaskStore>) -> Self {
        Self {
            task_registry: TaskRegistry::new(store),
            ..Self::default()
        }
    }
}

impl Default for DummyToolContext {
    fn default() -> Self {
        let commands = RecordedCommands::default();
        Self {
            working_directory: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            cancellation: CancellationToken::new(),
            task_registry: TaskRegistry::new(Arc::new(commands.0.clone())),
            bus: EventBus::new(),
            agent_id: AgentId::Main,
            commands,
        }
    }
}

impl ToolContext for DummyToolContext {
    fn working_directory(&self) -> PathBuf {
        self.working_directory.clone()
    }

    fn spawn_agent<'a>(
        &'a mut self,
        _task: String,
        _mode: SpawnMode,
        _fork_turns: aj_agent::tool::ForkTurns,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<SpawnResult, aj_agent::BoxError>> + Send + 'a>,
    > {
        Box::pin(async move { Err("spawn_agent not supported in DummyToolContext".into()) })
    }

    fn emit_update<'a>(
        &'a mut self,
        _partial: ToolDetails,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        // No-op: discards snapshots so tools can be exercised without a
        // bus subscriber.
        Box::pin(async {})
    }

    fn cancellation(&self) -> CancellationToken {
        self.cancellation.clone()
    }

    fn task_registry(&self) -> TaskRegistry {
        self.task_registry.clone()
    }

    fn agent_id(&self) -> AgentId {
        self.agent_id
    }

    fn start_background_task(
        &mut self,
        kind: TaskKind,
        label: String,
        output: Arc<dyn TaskOutputSource>,
    ) -> Result<StartedTask, aj_agent::BoxError> {
        let (id, cancel, driver) = self.task_registry.register_driver(
            self.agent_id,
            "dummy-call".to_string(),
            kind,
            label.clone(),
            output,
        )?;
        let events = TaskEventSink::new(
            self.bus.clone(),
            self.task_registry.clone(),
            self.agent_id,
            id,
            "dummy-call".to_string(),
            label,
        );
        Ok(StartedTask {
            id,
            cancel,
            events,
            driver,
        })
    }
}
