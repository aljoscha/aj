//! Frontend-agnostic per-session state.
//!
//! A [`SessionCore`] owns everything whose lifetime is one session and
//! that does not depend on a rendering backend: the agent, its sub-agent
//! registry, the session log and its journal, the bus subscriptions, the
//! staged settings, and the agent-lifecycle sets. A
//! frontend wraps a `SessionCore` in its own view type (the `aj` binary
//! adds an event pump plus the install/reconcile view work). Session
//! changes (new session, resume) build a fresh core and replace the old
//! one wholesale instead of mutating shared state back into a pristine
//! shape, so per-session state can never leak across session
//! boundaries.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex as StdMutex};

use aj_agent::events::{AgentId, AgentSettings};
use aj_agent::message::AgentMessage;
use aj_agent::queue::ContextHint;
use aj_agent::tool::TaskId;
use aj_agent::{
    Agent, AgentSeed, BoxError, RecordedTask, SharedAgent, SubAgentBuilder, SubAgentConfig,
    SubAgentRegistry, TaskRegistry, TaskStore,
};
use aj_conf::{AgentEnv, Config};
use aj_models::ThinkingConfig;
use aj_models::provider::Provider;
use aj_models::registry::ModelInfo;
use aj_models::types::{Speed, StreamOptions};
use aj_session::{Committed, Journal, PersistenceFailure, ProjectSessions, SessionLog, TaskRecord};
use aj_tools::tools::bash::{DetachedProcess, watch_background_bash};
use aj_wire::ForkPoint;
use anyhow::Result;
use tokio::sync::Mutex as TokioMutex;
use tokio::sync::mpsc::UnboundedReceiver;

use crate::recovery::{Recovered, RecoveredSubAgent};
use crate::session_setup::{
    AgentParts, PreparedLog, RestoreContext, RunConfigSnapshot, SessionSource, agent_parts_in,
    build_agent, freeze_system_prompt, prepare_log, restore_model_settings,
};

/// Terminal window title: `"<app title> - <session id> - <cwd basename>"`,
/// dropping the session-id segment (`"<app title> - <cwd basename>"`) when
/// `session_id` is empty. The `app_title` lets each frontend brand the
/// title with its own name.
pub fn window_title(app_title: &str, session_id: &str, cwd: &std::path::Path) -> String {
    let cwd = cwd
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    if session_id.is_empty() {
        format!("{app_title} - {cwd}")
    } else {
        format!("{app_title} - {session_id} - {cwd}")
    }
}

/// How a session comes into being and what the user sees announced
/// when it is installed.
pub enum SessionSpec {
    /// Mint a fresh session log.
    Create {
        entry: SessionEntry,
        /// Complete environment stated by this creation. `None` differs from
        /// an explicitly stated empty map in the on-disk creation entry.
        session_env: Option<BTreeMap<String, String>>,
    },
    /// Resume the identified log from disk.
    Resume {
        session_id: String,
        entry: SessionEntry,
    },
}

/// Whether the session is the process's first or replaces a previous
/// one. Decides the header-notice wording.
pub enum SessionEntry {
    Startup,
    Switch,
}

/// Why a session's driver loop returned.
pub enum SessionExit {
    /// The user quit (Ctrl+C / the quit command, or the terminal
    /// stream ended); the process shuts down.
    Quit,
    /// A resume pick: rebuild onto the identified session.
    Switch(String),
    /// Focus a stored thread without changing its runtime or siblings.
    SwitchThread(aj_wire::ThreadAddress),
    /// Confirmed removal may require replacing the current view.
    Delete {
        session: String,
        thread: Option<aj_session::ThreadId>,
        confirm: aj_wire::Deletion,
    },
    /// New session: rebuild onto a freshly minted session, on `host` when the
    /// peer serves more than one and the user named one (see
    /// [`SessionRequest::New`]).
    New { host: Option<String> },
    /// Create a thread at `target` with `prompt` as its first turn.
    Fork {
        target: ForkPoint,
        prompt: crate::composer::PreparedPrompt,
    },
}

/// A session change requested by a command or selector. The session's
/// driver loop maps it onto a [`SessionExit`] to change the client's view
/// without stopping work on the session it leaves.
#[derive(Debug, PartialEq, Eq)]
pub enum SessionRequest {
    /// Mint a session, on `host` when the user named one of the peer's hosts.
    ///
    /// `None` leaves the choice to the peer, which is what an absent host field
    /// on the wire asks for. A peer that will not answer it is asked
    /// the question by the frontend before the request is parked.
    New {
        host: Option<String>,
    },
    Resume(String),
    ResumeThread(aj_wire::ThreadAddress),
}

impl SessionRequest {
    pub fn into_exit(self) -> SessionExit {
        match self {
            SessionRequest::New { host } => SessionExit::New { host },
            SessionRequest::Resume(id) => SessionExit::Switch(id),
            SessionRequest::ResumeThread(address) => SessionExit::SwitchThread(address),
        }
    }
}

/// Loop-side staged settings for one sub-agent. Each axis is
/// `Some(..)` only if the user changed it for this agent; axes left
/// `None` keep whatever the agent itself holds (its spawn-time
/// inheritance). The `Option<Option<..>>` split on thinking/speed
/// matters: `Some(None)` means "explicitly set to off/standard".
///
/// Entries live in [`SessionCore::sub_overrides`] and are re-applied
/// idempotently at every turn start of the agent they belong to. An
/// entry is the user's standing choice for that agent.
#[derive(Default)]
pub struct SubAgentOverrides {
    /// Full bundle swap from a model-selector confirm: provider handle,
    /// model info, stream options, and the `(provider, id)` key.
    pub bundle: Option<(
        Arc<dyn Provider>,
        Arc<ModelInfo>,
        StreamOptions,
        (String, String),
    )>,
    pub thinking: Option<Option<ThinkingConfig>>,
    pub speed: Option<Option<Speed>>,
}

/// What a client holds of which agents work.
///
/// `running_agents` is what the latest `state` frame said: the main
/// agent when it has a turn in flight, and the sub-agents that have one.
/// Nothing else writes it, so a client that watched and one that attached
/// later hold the same set. The per-view spinner, the footer's
/// running-agent count and the agent picker read it. A host does not keep
/// one: it reads the session's turn state and its own turn set.
///
/// `compacting` is folded from the compaction events, which are in
/// flight only. An agent can be compacting without being in
/// `running_agents`, and the spinner treats an agent as busy when it is
/// in either set, which is how it animates during the summarizer call.
#[derive(Debug, Default)]
pub struct AgentLifecycle {
    running_agents: HashSet<AgentId>,
    compacting: HashSet<AgentId>,
}

impl AgentLifecycle {
    /// Whether the latest `state` frame said `id` has a turn in flight.
    pub fn is_running(&self, id: AgentId) -> bool {
        self.running_agents.contains(&id)
    }

    /// Owned snapshot of every agent currently in the running set.
    /// Order is unspecified.
    pub fn running_agents(&self) -> Vec<AgentId> {
        self.running_agents.iter().copied().collect()
    }

    /// Replace the running set with what a `state` frame says: whether
    /// the main agent works, and the sub-agents that do.
    pub fn set_running(&mut self, main: bool, subs: &[usize]) {
        self.running_agents.clear();
        if main {
            self.running_agents.insert(AgentId::Main);
        }
        let subs = subs.iter().map(|n| AgentId::Sub(*n));
        self.running_agents.extend(subs);
    }

    /// Whether `id` has an in-flight host-driven compaction.
    pub fn is_compacting(&self, id: AgentId) -> bool {
        self.compacting.contains(&id)
    }

    /// Owned snapshot of every agent currently marked compacting.
    /// Order is unspecified, and the caller can mutate the set while
    /// iterating the returned `Vec`.
    pub fn compacting_agents(&self) -> Vec<AgentId> {
        self.compacting.iter().copied().collect()
    }

    /// Record `id` as compacting.
    pub fn mark_compacting(&mut self, id: AgentId) {
        self.compacting.insert(id);
    }

    /// Clear `id`'s compacting mark. Idempotent.
    pub fn clear_compacting(&mut self, id: AgentId) {
        self.compacting.remove(&id);
    }
}

/// Post-build facts about the Main agent that the frontend needs after a
/// rebuild: the footer seed (settings and context window), read off the
/// freshly-built agent before it is shared behind a lock.
///
/// The context window is read off the agent's `model_info`, which a
/// synchronous caller can no longer do once the agent lives behind an
/// `Arc<TokioMutex>`. [`SessionCore::build`] captures it here so the
/// frontend can seed its footer without re-locking the agent.
pub struct MainAgentSeed {
    pub settings: AgentSettings,
    pub context_window: u64,
}

/// One thread's runtime, built once against an immutable journal binding.
/// Siblings share the session log, writer and ID allocator, not agents,
/// settings, task registries or evaluators. Navigation does not rebuild it.
pub struct SessionCore {
    /// The session's agent, freshly constructed for this session.
    /// Shared because a submit handler spawns a task that holds it
    /// across `agent.prompt(...).await`.
    pub agent: Arc<TokioMutex<Agent>>,
    /// The environment the agent was built against: base prompt,
    /// AGENTS.md/CLAUDE.md context files, discovered skills, working
    /// directory. The runtime takes only the assembled prompt, so the
    /// core keeps this for the startup context notice, the footer cwd,
    /// and the editor's autocomplete root.
    pub env: AgentEnv,
    /// The sub-agents this process holds a live agent for: the ones it
    /// spawned and the ones it built from their stored runs (see
    /// [`Self::rebuild_sub_agent`]). Injected into `agent`.
    pub registry: SubAgentRegistry,
    /// What a sub-agent built outside a tool call shares with `agent`.
    sub_agents: SubAgentBuilder,
    /// Background-task registry injected into `agent`; shared with the
    /// driver so session teardown can close the task tree. Frontend session switches do not end this
    /// lifetime: the host retains the core until idle release or shutdown.
    pub task_registry: TaskRegistry,
    /// Where the driver puts context the main agent reads before its next
    /// inference.
    pub context: ContextHint,
    /// Loop-side staged settings overrides, keyed by sub-agent id. The
    /// model and thinking-effort selectors write entries when the user
    /// changes a sub-agent's settings; the turn primitive re-applies
    /// them at every turn start. Sub ids are per-session, so the map
    /// resets naturally with the core. A sub-agent with no entry runs
    /// with whatever it already holds (spawn-time inheritance).
    pub sub_overrides: Arc<StdMutex<HashMap<usize, SubAgentOverrides>>>,
    /// What the session's next turn runs against. Per session, so a
    /// model change or a resumed session's restored bundle cannot leak
    /// into another live session (see [`RunConfigSnapshot`]).
    pub run_config: Arc<StdMutex<RunConfigSnapshot>>,
    /// The session's on-disk session log, shared with the
    /// journal.
    pub log: Arc<TokioMutex<SessionLog>>,
    /// Convenience copy of the log's session id, readable without
    /// locking `log`.
    pub session_id: String,
    /// Shared by thread runtimes so concurrently spawned children have distinct IDs.
    pub sub_agent_ids: aj_agent::SubAgentIds,
    /// Notices produced by resume-time settings restoration (what was
    /// restored, or why a recorded value was kept out). Pumped onto the
    /// chat scrollback by the caller after install.
    pub restore_notices: Vec<String>,
    /// The thread's goal as the open found it, already paused if it was
    /// being pursued.
    pub goal: Option<aj_agent::goal::Goal>,
    /// Whether the session ever recorded a goal.
    pub goal_history: bool,
    /// What this open owes the first client it serves, each once: that
    /// its resume repaired an interrupted final write, and one notice for
    /// each sub-agent it could not restore.
    open_notices: StdMutex<Vec<String>>,
    /// The task records the open found running, until
    /// [`Self::event_stream`] starts watching them.
    watch: StdMutex<Vec<(AgentId, TaskRecord)>>,
    /// The one writer of `log` while the session is hosted (see [`Journal`]). A host closes
    /// it before it releases the session lock. It also holds what waits
    /// for each agent: pending input and undelivered task notifications.
    pub(crate) journal: Journal,
}

/// A sub-agent's stored run, as an agent is built from it.
struct SubAgentRun {
    pending_run: Option<crate::recovery::PendingRun>,
    spawned_by_oracle: bool,
    inherit_context: bool,
    parent_model: Option<(String, String, String)>,
    settings: aj_session::SessionSettings,
    transcript: Vec<AgentMessage>,
    code_mode_store: BTreeMap<String, serde_json::Value>,
    usage: aj_models::types::Usage,
}

/// Records a session's background tasks through its journal.
struct SessionTaskStore(Journal);

impl TaskStore for SessionTaskStore {
    fn allocate(&self) -> Result<TaskId, BoxError> {
        Ok(self.0.allocate_task()?)
    }

    fn record(&self, task: &RecordedTask) -> Result<(), BoxError> {
        // Bash is the one tool whose work is recorded.
        let process: DetachedProcess = serde_json::from_value(task.state.clone())?;
        let record = TaskRecord {
            id: task.id,
            owner: task.owner,
            call_id: task.call_id.clone(),
            command: task.label.clone(),
            pid: process.pid,
            process_start: process.start_time,
            output_path: process.output_path,
            exit_path: process.exit_path,
            started_at: chrono::Utc::now(),
        };
        Ok(self.0.start_task(&record)?)
    }

    fn finish(&self, id: TaskId, owner: AgentId, notice: &AgentMessage) -> Result<(), BoxError> {
        Ok(self.0.finish_task(id, owner, notice)?)
    }
}

impl SessionCore {
    /// Build the frontend-agnostic half of a session bound to `spec`.
    ///
    /// Performs the setup that doesn't touch a rendering backend: log
    /// resolve (create/resume), the recovery of what a resumed session's
    /// last host left ([`crate::recovery::recover`]) and its installation
    /// ([`Self::install`]), resume-time
    /// settings restoration (when `restore` is supplied, the log's
    /// recorded model/thinking/speed are written back into the shared
    /// run-config snapshot before the agent is built), agent
    /// construction off the run-config snapshot, transcript /
    /// system-prompt / sub-agent-counter seeding, and the bus
    /// subscriptions. A fresh log additionally gets its initial settings
    /// record so a later resume can restore it.
    ///
    /// Returns the core plus a [`MainAgentSeed`]: the Main agent's
    /// footer settings and context window, read off the owned agent
    /// before it is shared. The frontend uses the seed to build its
    /// footer without re-locking the agent.
    ///
    /// On error nothing is shared or installed; the caller's session
    /// loop falls back to the previous session.
    pub fn build(
        config: &Config,
        run_config: RunConfigSnapshot,
        persistence: &ProjectSessions,
        spec: &SessionSpec,
        restore: Option<&RestoreContext>,
    ) -> Result<(SessionCore, MainAgentSeed)> {
        let source = match spec {
            SessionSpec::Create { session_env, .. } => SessionSource::Create {
                session_env: session_env.clone(),
            },
            SessionSpec::Resume { session_id, .. } => SessionSource::Resume {
                session_id: session_id.clone(),
            },
        };
        // The initial agent and each turn read this thread's settings.
        let run_config = Arc::new(StdMutex::new(run_config));

        // Resolve and settle the log and, on a resume with restoration
        // enabled, write its recorded settings back into the shared run
        // config before the agent is built off it.
        let PreparedLog {
            mut log,
            mut recovered,
            restore_notices,
            session_env,
        } = prepare_log(persistence, &source, &run_config, restore)?;

        // The agent is built off the run-config snapshot, which at this
        // point reflects both runtime model and thinking-effort choices and
        // any settings just restored from the resumed log.
        let settings = {
            let cfg = run_config.lock().expect("run config mutex poisoned");
            cfg.settings()
        };
        let AgentParts {
            tools,
            env,
            include_skills,
        } = agent_parts_in(
            config,
            &run_config.lock().expect("run config mutex poisoned"),
            log.working_directory().to_path_buf(),
        );

        // Freeze the system prompt (fresh log) or reuse the persisted
        // one (resume).
        let frozen_prompt = freeze_system_prompt(
            &mut log,
            &env,
            include_skills,
            source.creation_env(),
            &run_config.lock().expect("run config mutex poisoned"),
        )?;
        if matches!(source, SessionSource::Create { .. }) {
            let accounts = run_config
                .lock()
                .expect("run config mutex poisoned")
                .accounts
                .snapshot();
            for (provider, account) in accounts {
                log.append(
                    AgentId::Main,
                    aj_session::LogEntryKind::AccountChange {
                        provider: provider.to_string(),
                        account: Some(account.to_string()),
                    },
                )?;
            }
        }

        let session_id = log.session_id().to_string();
        let system_prompt = log.system_prompt()?.unwrap_or_default();
        // The floor of the sub-agent counter, so that a freshly minted
        // sub-agent id does not collide with a thread already stored.
        let sub_agent_counter = log.max_agent_id().unwrap_or(0);
        let sub_agent_ids = aj_agent::SubAgentIds::new(sub_agent_counter);

        // The log is written through its journal from here on. The agent,
        // and each sub-agent built from the builder below, stores through
        // it. What they announce without storing reaches the journal's
        // stream from their bus.
        let log = Arc::new(TokioMutex::new(log));
        let journal = Journal::new(Arc::clone(&log));

        // Fresh task registry, shared with the main loop's wake
        // triggers; its session-scoped cancellation root is fired when
        // the session winds down.
        let task_registry = TaskRegistry::new(Arc::new(SessionTaskStore(journal.clone())));

        let mut agent = build_agent(
            config,
            &run_config.lock().expect("run config mutex poisoned"),
            tools,
            env.working_directory.clone(),
            journal.store(),
            task_registry.clone(),
        );
        if journal.id().is_none() {
            let journal = journal.clone();
            let run_config = Arc::clone(&run_config);
            agent.defer_session_id(move || {
                let thread = journal.id().expect("input commits before inference");
                let key = thread.to_string();
                run_config
                    .lock()
                    .expect("run config mutex poisoned")
                    .set_thread_identity(Some(key.clone()));
                key
            });
        }
        agent.set_sub_agent_ids(sub_agent_ids.clone());
        agent.set_session_env(session_env.unwrap_or_default());
        // The settled main agent's transcript and Code Mode values.
        agent.seed_session(AgentSeed {
            transcript: std::mem::take(&mut recovered.main.transcript),
            assembled_system_prompt: Some(frozen_prompt),
            sub_agent_counter,
            code_mode_store: std::mem::take(&mut recovered.main.code_mode_store),
        });
        agent.seed_usage(std::mem::take(&mut recovered.main.usage));

        // Fresh, empty registry. A sub-agent of an earlier process enters
        // it when its stored run is picked up.
        let registry = SubAgentRegistry::default();
        agent.set_sub_agent_registry(registry.clone());

        let context = agent.context_hint();

        // Read the Main agent's footer seed off the owned agent before
        // it is shared: a synchronous caller can't read `model_info`
        // through the lock later.
        let seed = MainAgentSeed {
            settings,
            context_window: agent.model_info().context_window,
        };

        journal.forward(&agent.event_subscriptions());
        let child_policy = crate::turn::TurnPolicy::from_config(config);
        agent.set_child_context_management(crate::compaction::child_context_policy(
            journal.clone(),
            move || child_policy,
        ));
        let sub_agents = agent.sub_agent_builder();

        let core = SessionCore {
            agent: Arc::new(TokioMutex::new(agent)),
            env,
            registry,
            sub_agents,
            task_registry,
            context,
            sub_overrides: Arc::new(StdMutex::new(HashMap::new())),
            run_config,
            log,
            session_id,
            sub_agent_ids,
            restore_notices,
            goal: recovered.goal.take(),
            goal_history: recovered.goal_history,
            open_notices: StdMutex::new(std::mem::take(&mut recovered.notices)),
            watch: StdMutex::new(Vec::new()),
            journal,
        };
        core.install(recovered, &system_prompt, config, restore);
        Ok((core, seed))
    }

    /// Build one stored thread without changing the session's other runtimes.
    /// The supplied journal remains bound to this Main thread for its lifetime.
    pub(crate) async fn build_branch(
        config: &Config,
        run_config: RunConfigSnapshot,
        log: Arc<TokioMutex<SessionLog>>,
        journal: Journal,
        sub_agent_ids: aj_agent::SubAgentIds,
        restore: Option<&RestoreContext>,
    ) -> Result<Self> {
        let thread = journal.id().expect("a bound journal has a stored thread");
        let (session_id, working_directory) = {
            let log = log.lock().await;
            (
                log.session_id().to_owned(),
                log.thread_working_directory(thread)?,
            )
        };
        let mut recovered = journal
            .record_with(|log| crate::recovery::recover(log))
            .await?;
        let recorded_prompt = journal.lock().await.system_prompt()?;
        let run_config = Arc::new(StdMutex::new(run_config));
        run_config
            .lock()
            .expect("run config mutex poisoned")
            .accounts
            .replace(recovered.main.settings.accounts.clone());
        let restore_notices = match restore {
            Some(restore) => crate::session_setup::restore_session_settings(
                &run_config,
                &recovered.main.settings,
                restore,
            ),
            None => crate::settings::speed_fallback_notices(
                &run_config.lock().expect("run config mutex poisoned"),
            ),
        };
        run_config
            .lock()
            .expect("run config mutex poisoned")
            .set_thread_identity(Some(thread.to_string()));
        let AgentParts {
            tools,
            env,
            include_skills,
        } = agent_parts_in(
            config,
            &run_config.lock().expect("run config mutex poisoned"),
            working_directory,
        );
        // A legacy history can lack a frozen prompt. Assemble one for
        // this runtime without appending to the imported history.
        let system_prompt = recorded_prompt
            .unwrap_or_else(|| crate::system_prompt::assemble_system_prompt(&env, include_skills));
        let task_registry = TaskRegistry::new(Arc::new(SessionTaskStore(journal.clone())));
        let mut agent = build_agent(
            config,
            &run_config.lock().expect("run config mutex poisoned"),
            tools,
            env.working_directory.clone(),
            journal.store(),
            task_registry.clone(),
        );
        agent.set_sub_agent_ids(sub_agent_ids.clone());
        agent.set_session_env(recovered.session_env.clone().unwrap_or_default());
        agent.seed_session(AgentSeed {
            transcript: std::mem::take(&mut recovered.main.transcript),
            assembled_system_prompt: Some(system_prompt.clone()),
            sub_agent_counter: 0,
            code_mode_store: std::mem::take(&mut recovered.main.code_mode_store),
        });
        agent.seed_usage(std::mem::take(&mut recovered.main.usage));
        let registry = SubAgentRegistry::default();
        agent.set_sub_agent_registry(registry.clone());
        let context = agent.context_hint();
        journal.forward(&agent.event_subscriptions());
        let sub_agents = agent.sub_agent_builder();
        let core = SessionCore {
            agent: Arc::new(TokioMutex::new(agent)),
            env,
            registry,
            sub_agents,
            task_registry,
            context,
            sub_overrides: Arc::new(StdMutex::new(HashMap::new())),
            run_config,
            log,
            session_id,
            sub_agent_ids,
            restore_notices,
            goal: recovered.goal.take(),
            goal_history: recovered.goal_history,
            open_notices: StdMutex::new(std::mem::take(&mut recovered.notices)),
            watch: StdMutex::new(Vec::new()),
            journal,
        };
        core.install(recovered, &system_prompt, config, restore);
        Ok(core)
    }

    /// Install a settled session in this live one: build the sub-agents
    /// the last host left work for, and keep the task id counter above the
    /// ids already minted. Nothing here writes or can fail, and no turn
    /// starts. What waits for an agent is not installed: the agent asks
    /// the session's store for it at its next ordinary drain point.
    ///
    /// The commands found running are watched from [`Self::event_stream`]
    /// on, so that their `TaskStart` reaches the stream.
    fn install(
        &self,
        recovered: Recovered,
        system_prompt: &str,
        config: &Config,
        restore: Option<&RestoreContext>,
    ) {
        let mut watch = Vec::new();
        let running = |agent: AgentId, tasks: Vec<TaskRecord>| {
            tasks.into_iter().map(move |task| (agent, task))
        };
        watch.extend(running(AgentId::Main, recovered.main.tasks));
        for (n, sub) in recovered.sub_agents {
            let RecoveredSubAgent {
                mut agent,
                spawned_by_oracle,
                inherit_context,
                parent_model,
                pending_run,
            } = sub;
            let run = SubAgentRun {
                pending_run,
                spawned_by_oracle,
                inherit_context,
                parent_model,
                settings: std::mem::take(&mut agent.settings),
                transcript: std::mem::take(&mut agent.transcript),
                code_mode_store: std::mem::take(&mut agent.code_mode_store),
                usage: std::mem::take(&mut agent.usage),
            };
            self.build_sub_agent(n, run, system_prompt, config, restore);
            watch.extend(running(AgentId::Sub(n), agent.tasks));
        }
        *self.watch.lock().expect("watch mutex poisoned") = watch;
    }

    /// Hosted clients receive restoration notices through the same stream,
    /// after their opening state. Direct print-mode callers retain the list.
    pub(crate) fn prepare_host_notices(&mut self) {
        self.open_notices
            .lock()
            .expect("notices mutex poisoned")
            .extend(std::mem::take(&mut self.restore_notices));
    }

    /// Take the notices this open owes the first client it serves, each
    /// once: that its resume repaired an interrupted final write, and one
    /// for each sub-agent it could not restore.
    pub fn take_open_notices(&self) -> Vec<String> {
        std::mem::take(&mut *self.open_notices.lock().expect("notices mutex poisoned"))
    }

    /// What the session's journal commits from now on, as a stream in
    /// commit order, plus the one-shot storage-failure signal the owning
    /// driver ends the materialization on.
    ///
    /// Call this once, before the first turn: a write committed earlier is
    /// not in the stream. The supervised driver starts task watchers
    /// after subscription so this stream carries their TaskStart events.
    pub async fn event_stream(
        &mut self,
    ) -> (
        UnboundedReceiver<Committed>,
        tokio::sync::oneshot::Receiver<PersistenceFailure>,
    ) {
        let (failure_signal, failures) = tokio::sync::oneshot::channel();
        self.log.lock().await.install_failure_signal(failure_signal);
        let stream = self.journal.stream();
        (stream, failures)
    }

    /// Start watchers only after this thread has joined the session's stream router.
    pub(crate) async fn start_watching_tasks(&self) {
        let watch = std::mem::take(&mut *self.watch.lock().expect("watch mutex poisoned"));
        for (owner, task) in watch {
            // Nothing else holds an agent before the first turn.
            if let Some(agent) = self.resolve_agent(owner) {
                let agent = agent.lock().await;
                watch_background_bash(&agent, crate::recovery::saved_bash_task(&task));
            }
        }
    }

    /// Build sub-agent `n` from its stored run on the selected thread and
    /// retain it, so it is prompted like one this process spawned. `runs`
    /// is a read of its runs there (see
    /// [`aj_session::SessionLog::branch_read`]) and `system_prompt` the
    /// session's. `None` when the thread shows no run of that sub-agent.
    ///
    /// See [`Self::build_sub_agent`] for what is and is not rebuilt.
    pub fn rebuild_sub_agent(
        &self,
        runs: &aj_session::LogSnapshot,
        system_prompt: &str,
        n: usize,
        config: &Config,
        restore: Option<&RestoreContext>,
    ) -> Option<SharedAgent> {
        let turn = self.journal.turn(AgentId::Sub(n));
        let sub = crate::recovery::read_sub_agent_run(runs, n, turn)?;
        let run = SubAgentRun {
            pending_run: sub.pending_run,
            spawned_by_oracle: sub.spawned_by_oracle,
            inherit_context: sub.inherit_context,
            parent_model: sub.parent_model,
            settings: sub.agent.settings,
            transcript: sub.agent.transcript,
            code_mode_store: sub.agent.code_mode_store,
            usage: sub.agent.usage,
        };
        Some(self.build_sub_agent(n, run, system_prompt, config, restore))
    }

    /// Build sub-agent `n` from `run`, its stored run, and retain it.
    /// Reads nothing from the store and cannot fail.
    ///
    /// The agent continues the run: its transcript is the run's model
    /// context, its settings are the spawn record's with the changes
    /// recorded since, and it shares the session's environment, tasks and
    /// store. Its tools and prompt suffix are those the tool that spawned
    /// it gives a new sub-agent under `config` now, derived once here. A
    /// recorded model this host cannot resolve falls back to that tool's
    /// current one.
    ///
    /// Not rebuilt: what the spawning agent held in
    /// memory only when it spawned (the `image_block` setting comes from
    /// `config` instead). An unfinished foreground assignment is rebuilt,
    /// but its report goes through the host rather than the lost tool call.
    fn build_sub_agent(
        &self,
        n: usize,
        run: SubAgentRun,
        system_prompt: &str,
        config: &Config,
        restore: Option<&RestoreContext>,
    ) -> SharedAgent {
        let oracle = run.spawned_by_oracle;
        let (mut model, session_id, tasks_dir) = {
            let run_config = self.run_config.lock().expect("run config mutex poisoned");
            let model = if oracle {
                run_config.oracle.clone()
            } else {
                run_config.main.clone()
            };
            let tasks_dir = run_config.tasks_dir.clone();
            (model, run_config.session_id.clone(), tasks_dir)
        };
        // A scripted host resolves no models, as for the main agent.
        if let Some(restore) = restore {
            for notice in restore_model_settings(&mut model, &run.settings, restore) {
                tracing::info!("sub-agent {n}: {notice}");
            }
            let accounts = {
                let run_config = self.run_config.lock().expect("run config mutex poisoned");
                run_config.accounts.clone()
            };
            let provider = model.model_info.provider.clone();
            accounts.install(&mut model.stream_options, &restore.auth, &provider);
        }
        let mut bundle = if oracle {
            crate::oracle::child_config(config, &model, session_id, tasks_dir.as_deref())
        } else {
            crate::turn::sub_agent_config(
                config,
                &model,
                session_id,
                tasks_dir.as_deref(),
                run.inherit_context,
            )
        };
        if run.inherit_context {
            let cfg = self.run_config.lock().expect("run config mutex poisoned");
            crate::oracle::configure_tool(&mut bundle.tools, config, &cfg);
        }
        bundle.stream_options.prompt_cache_key =
            if run
                .parent_model
                .as_ref()
                .is_some_and(|(provider, api, id)| {
                    *provider == model.model_info.provider
                        && *api == model.model_info.api
                        && *id == model.model_info.id
                })
            {
                bundle
                    .stream_options
                    .effective_prompt_cache_key()
                    .map(str::to_owned)
            } else {
                None
            };
        let usage = run.usage;
        let mut agent = self.sub_agents.build(SubAgentConfig {
            agent_id: n,
            bundle,
            restrict_tools: oracle,
            inherit_context: run.inherit_context,
            system_prompt: system_prompt.to_string(),
            disabled_tools: config.disabled_tools.clone(),
            block_images: config.image_block,
            code_mode: config.code_mode,
            transcript: run.transcript,
            code_mode_store: run.code_mode_store,
        });
        agent.seed_usage(usage);
        // A run no call or task survived for is ended by the agent's own
        // turns, or by this host for one that is killed.
        let restored = run.pending_run.as_ref();
        let restored = restored.map(|pending| agent.restore_run(!pending.background));
        let agent: SharedAgent = Arc::new(TokioMutex::new(agent));
        self.registry
            .insert_with_run(n, Arc::clone(&agent), restored);
        agent
    }

    /// Resolve an `AgentId` to its live handle: the main agent for
    /// `Main`, a retained sub-agent for `Sub(n)`. `None` for a sub-agent
    /// this process does not hold (see [`Self::rebuild_sub_agent`]).
    pub fn resolve_agent(&self, id: AgentId) -> Option<SharedAgent> {
        match id {
            AgentId::Main => Some(Arc::clone(&self.agent)),
            AgentId::Sub(n) => self.registry.get(n),
        }
    }

    /// Decompose the core into an owned agent, its shared log and its
    /// journal, for headless turn tests that drive the agent directly.
    ///
    /// The agent is uniquely held after [`Self::build`] (the bus
    /// subscriptions keep handles, not agent clones), so unwrapping it
    /// out of the `Arc<TokioMutex>` cannot fail. The agent keeps
    /// committing to the log through its bus.
    #[cfg(any(test, feature = "test-support"))]
    pub fn into_test_agent(self) -> (Agent, Arc<TokioMutex<SessionLog>>, Journal) {
        let agent = Arc::try_unwrap(self.agent)
            .unwrap_or_else(|_| unreachable!("core.agent is uniquely held after build"))
            .into_inner();
        (agent, self.log, self.journal)
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn window_title_includes_session_id() {
        assert_eq!(
            window_title("AJ", "abc123", Path::new("/home/user/project")),
            "AJ - abc123 - project"
        );
    }

    #[test]
    fn window_title_drops_empty_session_id() {
        assert_eq!(
            window_title("AJ", "", Path::new("/home/user/project")),
            "AJ - project"
        );
    }

    #[test]
    fn window_title_uses_cwd_basename() {
        // A nested path yields only its last component.
        assert_eq!(
            window_title("AJ", "s", Path::new("/a/b/c/deep/leaf")),
            "AJ - s - leaf"
        );
    }

    #[test]
    fn window_title_brands_with_the_app_title() {
        // The app-title argument is what leads the title, so each frontend
        // brands it with its own name.
        assert!(
            window_title("aj", "s", Path::new("/proj")).starts_with("aj - "),
            "lowercase app title leads the window title"
        );
        assert!(
            window_title("AJ", "s", Path::new("/proj")).starts_with("AJ - "),
            "uppercase app title leads the window title"
        );
    }
}
