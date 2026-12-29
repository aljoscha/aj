//! Session setup.
//!
//! A session assembles these things at startup: the run-config
//! snapshot (provider/model/thinking/speed merged from CLI > env >
//! config), the session log (created, or resumed and settled by
//! [`crate::recovery::recover`]), resume-time settings restoration, the agent
//! itself, and the system-prompt freeze + transcript seed. This module
//! owns those steps. The host wraps the sub-agent registry, bus
//! subscriptions and event pump around them.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};

use aj_agent::events::{AgentId, AgentSettings};
use aj_agent::store::SessionStore;
use aj_agent::tool::ErasedToolDefinition;
use aj_agent::{Agent, TaskRegistry};
use aj_conf::{AgentEnv, Config, ConfigSpeed, ConfigThinkingDisplay, ConfigThinkingLevel};
use aj_models::auth::AuthStorage;
use aj_models::provider::Provider;
use aj_models::registry::{ModelInfo, ModelRegistry};
use aj_models::types::{Speed, StreamOptions, ThinkingLevel};
use aj_models::{
    ThinkingConfig, speed_name, thinking_config_from_name, thinking_config_name,
    verbosity_from_name, verbosity_name,
};
use aj_session::{LogEntryKind, ProjectSessions, SessionLog};
use aj_tools::{BuiltinToolOptions, builtin_tools_for_model};
use anyhow::{Context, Result};

use crate::SYSTEM_PROMPT;
use crate::cli::args::Args;
use crate::host::{HostSetup, SessionHost};
use crate::model::{ModelSelection, ResolvedModel};
use crate::recovery::Recovered;
use crate::settings::ConfigLayers;

/// Loop-side snapshot of the agent's run configuration.
///
/// The interactive loop spawns each turn into a task that holds the
/// agent `TokioMutex` for the turn's entire duration, so the loop
/// itself must never `agent.lock().await`. That would suspend the
/// whole `select!` (including its Ctrl+C arm) until the turn ends.
///
/// This snapshot is therefore the loop-side source of truth for "what
/// the next turn runs against". The model and thinking selectors
/// mutate it without touching the agent. The footer renders the active
/// model and effort from it. The submit handler copies it into the
/// agent just before each turn starts (while holding the turn's own
/// lock, which is uncontended because no turn is in flight yet). A
/// model or thinking change made mid-turn is thus accepted (and shown
/// in the footer) immediately, but only takes effect on the *next*
/// turn. The in-flight turn keeps the config it captured when it
/// started.
///
/// What lives here is what the user stages for the *next* turn. Values
/// that are simply read from the effective config, like the tool
/// catalog's inputs, are deliberately not copied in. The interactive
/// turn reads those from the effective config itself, so a settings
/// change cannot leave a stale copy behind here.
///
/// Each user thread has its own snapshot. Model choices and cache
/// identities must not bleed across threads, even in one session.
#[derive(Clone)]
pub struct RunConfigSnapshot {
    pub main: ModelConfig,
    pub oracle: ModelConfig,
    /// Provider-local choices shared by every model in this session.
    pub accounts: crate::model::SessionAccounts,
    /// Thread identity, available after the first commit and
    /// restored to each turn's stream options after any model-bundle rebuild.
    pub session_id: Option<String>,
    /// Where the session's background tasks write their files. Before opening the store,
    /// commands write to the temp directory.
    pub tasks_dir: Option<PathBuf>,
}

/// A resolved model and the inference settings staged for its next turn.
/// Main and Oracle own independent values with identical edit and restore rules.
#[derive(Clone)]
pub struct ModelConfig {
    pub provider: Arc<dyn Provider>,
    pub model_info: Arc<ModelInfo>,
    pub stream_options: StreamOptions,
    pub thinking: Option<ThinkingConfig>,
    /// Canonical choice, retained because provider-specific display mappings
    /// are lossy and cannot reconstruct the user's selection.
    pub thinking_display: Option<ConfigThinkingDisplay>,
    /// Requested speed. Providers resolve it independently against model capabilities.
    /// Unsupported modes retain the preference and use standard inference.
    pub speed: Option<Speed>,
    /// Selector identity. A scripted bundle can use a launch provider id that
    /// differs from its synthetic model metadata's provider.
    pub model_key: (String, String),
}

impl ModelConfig {
    /// The staged identity for the next turn, not the running agent's lagging copy.
    pub fn settings(&self) -> AgentSettings {
        AgentSettings {
            context_window: self.model_info.context_window,
            provider: self.model_key.0.clone(),
            model_id: self.model_key.1.clone(),
            thinking: thinking_config_name(self.thinking.as_ref()).to_string(),
            thinking_display: thinking_display_name(self.thinking_display).to_string(),
            speed: speed_name(self.speed.as_ref()).to_string(),
            verbosity: verbosity_name(self.stream_options.verbosity).to_string(),
        }
    }
}

impl RunConfigSnapshot {
    pub(crate) fn set_thread_identity(&mut self, identity: Option<String>) {
        self.main.stream_options.session_id.clone_from(&identity);
        self.oracle.stream_options.session_id.clone_from(&identity);
        self.session_id = identity;
    }

    /// Set one session preference while keeping model-specific resolution in providers.
    pub fn set_speed(&mut self, speed: Option<Speed>) {
        for model in [&mut self.main, &mut self.oracle] {
            model.speed = speed.clone();
            model.stream_options.speed = speed.clone();
        }
    }

    /// Bind both models to the session's provider-local account choices.
    pub fn bind_accounts(&mut self, auth: &AuthStorage) {
        for model in [&mut self.main, &mut self.oracle] {
            self.accounts
                .install_model(&mut model.stream_options, auth, &model.model_info);
        }
    }

    /// The main agent's staged identity, used by the session footer.
    pub fn settings(&self) -> AgentSettings {
        self.main.settings()
    }
}

/// Resolves the process defaults for each session the host materializes.
///
/// Config-backed axes are read from the live effective config. Launch CLI and
/// environment values remain fixed above them. Endpoint overrides belong to
/// the project that supplied them, not every session the host serves.
pub struct RunConfigDefaults {
    startup: RunConfigSnapshot,
    source: DefaultSource,
}

enum DefaultSource {
    Fixed,
    Layered {
        launch_model_api: Option<String>,
        launch_model_name: Option<String>,
        launch_model_url: Option<String>,
        startup_model_url: Option<String>,
        startup_oracle_model_url: Option<String>,
        launch_thinking: Option<ConfigThinkingLevel>,
        launch_speed: Option<Speed>,
        startup_model_api: Option<String>,
        startup_model_name: Option<String>,
        scripted: bool,
        registry: Arc<ModelRegistry>,
        auth: AuthStorage,
    },
}

impl RunConfigDefaults {
    /// A fixed seed for injected hosts and test fixtures that have no parsed
    /// launch or registry-backed config to resolve again.
    pub fn fixed(startup: RunConfigSnapshot) -> Self {
        Self {
            startup,
            source: DefaultSource::Fixed,
        }
    }

    /// Capture launch provenance while leaving config-backed values live.
    /// `registry` is the host's startup snapshot, also used for initial model
    /// resolution and the catalog exposed to its clients.
    pub fn layered(
        args: &Args,
        config: &Config,
        startup: RunConfigSnapshot,
        speed: Option<Speed>,
        auth: &AuthStorage,
        registry: Arc<ModelRegistry>,
    ) -> Self {
        Self {
            startup,
            source: DefaultSource::Layered {
                launch_model_api: args.model_api.clone(),
                launch_model_name: args.model_name.clone(),
                launch_model_url: args.model_url.clone(),
                startup_model_url: config.model_url.clone(),
                startup_oracle_model_url: config.oracle_model_url.clone(),
                launch_thinking: args.thinking,
                launch_speed: args.speed.is_some().then_some(speed).flatten(),
                startup_model_api: args.model_api.clone().or_else(|| config.model_api.clone()),
                startup_model_name: args
                    .model_name
                    .clone()
                    .or_else(|| config.model_name.clone()),
                scripted: args.scripted.is_some(),
                registry,
                auth: auth.clone(),
            },
        }
    }

    pub(crate) fn startup(&self) -> &RunConfigSnapshot {
        &self.startup
    }

    /// Resolve one independent session snapshot from the current effective
    /// config and the launch values captured above it.
    pub fn resolve(
        &self,
        config: &Config,
        session_auth: &AuthStorage,
    ) -> Result<RunConfigSnapshot> {
        self.resolve_defaults(config, session_auth, true)
    }

    /// Resolve another project's defaults. Use its endpoints even when the
    /// model names match the launch project, retaining explicit CLI/env values.
    pub fn resolve_in_project(
        &self,
        config: &Config,
        session_auth: &AuthStorage,
    ) -> Result<RunConfigSnapshot> {
        self.resolve_defaults(config, session_auth, false)
    }

    fn resolve_defaults(
        &self,
        config: &Config,
        session_auth: &AuthStorage,
        startup_project: bool,
    ) -> Result<RunConfigSnapshot> {
        let DefaultSource::Layered {
            launch_model_api,
            launch_model_name,
            launch_model_url,
            startup_model_url,
            startup_oracle_model_url,
            launch_thinking,
            launch_speed,
            startup_model_api,
            startup_model_name,
            scripted,
            registry,
            auth,
        } = &self.source
        else {
            let mut run = self.startup.clone();
            run.accounts = crate::model::SessionAccounts::default();
            run.bind_accounts(session_auth);
            return Ok(run);
        };

        let thinking =
            crate::model::default_thinking_from_config((*launch_thinking).or(config.thinking));
        let speed = launch_speed
            .clone()
            .or_else(|| crate::model::speed_from_config(config.speed.as_ref()));

        let selection = ModelSelection {
            api: launch_model_api
                .clone()
                .or_else(|| config.model_api.clone()),
            name: launch_model_name
                .clone()
                .or_else(|| config.model_name.clone()),
            url: launch_model_url.clone().or_else(|| {
                if startup_project {
                    startup_model_url.clone()
                } else {
                    config.model_url.clone()
                }
            }),
        };
        let mut oracle_defaults = crate::oracle::defaults(config);
        if startup_project {
            oracle_defaults
                .model_url
                .clone_from(startup_oracle_model_url);
        }
        let oracle = resolve_model_defaults(&oracle_defaults, registry, auth)
            .context("failed to resolve Oracle model from registry")?;
        let model_unchanged =
            selection.api == *startup_model_api && selection.name == *startup_model_name;
        if *scripted && model_unchanged {
            let mut run = self.startup.clone();
            run.oracle = oracle;
            run.accounts = crate::model::SessionAccounts::default();
            run.bind_accounts(session_auth);
            run.main.thinking = thinking;
            run.main.thinking_display = config.thinking_display;
            run.set_speed(speed.clone());
            crate::model::apply_thinking_display(
                &mut run.main.stream_options,
                config.thinking_display,
            );
            crate::model::apply_verbosity(&mut run.main.stream_options, config.verbosity);
            return Ok(run);
        }

        let ResolvedModel {
            provider,
            model_info,
            stream_options,
        } = crate::model::resolve(registry, auth, &selection, speed.clone())
            .context("failed to resolve current session defaults")?;
        let model_key = (model_info.provider.clone(), model_info.id.clone());
        let main = build_model_config(
            config,
            ResolvedModel {
                provider,
                model_info,
                stream_options,
            },
            model_key,
            thinking,
            speed.clone(),
        );
        let mut run = RunConfigSnapshot {
            main,
            oracle,
            accounts: Default::default(),
            session_id: None,
            tasks_dir: None,
        };
        run.set_speed(speed);
        run.bind_accounts(session_auth);
        Ok(run)
    }
}

/// Returns the canonical name used in state-frame settings.
pub fn thinking_display_name(display: Option<ConfigThinkingDisplay>) -> &'static str {
    match display {
        None => "default",
        Some(ConfigThinkingDisplay::Summarized) => "summarized",
        Some(ConfigThinkingDisplay::Detailed) => "detailed",
        Some(ConfigThinkingDisplay::Omitted) => "omitted",
    }
}

/// Parses the canonical state-frame thinking-display vocabulary.
pub fn thinking_display_from_name(name: &str) -> Option<Option<ConfigThinkingDisplay>> {
    match name {
        "default" => Some(None),
        "summarized" => Some(Some(ConfigThinkingDisplay::Summarized)),
        "detailed" => Some(Some(ConfigThinkingDisplay::Detailed)),
        "omitted" => Some(Some(ConfigThinkingDisplay::Omitted)),
        _ => None,
    }
}

/// Dependencies for resume-time settings restoration: the model
/// catalog to resolve recorded `(provider, model_id)` pairs against,
/// and the credential store backing the rebuilt bundle's lazy API-key
/// resolver. `None` on the scripted path (and in tests) disables
/// restoration.
#[derive(Clone)]
pub struct RestoreContext {
    pub registry: Arc<ModelRegistry>,
    pub auth: AuthStorage,
}

/// Construct the loop-side run-config snapshot from a resolved
/// provider bundle, fanning the configured thinking-display onto the
/// stream options.
pub(crate) fn build_model_config(
    config: &Config,
    bundle: ResolvedModel,
    model_key: (String, String),
    thinking: Option<ThinkingConfig>,
    speed: Option<Speed>,
) -> ModelConfig {
    let ResolvedModel {
        provider,
        model_info,
        mut stream_options,
    } = bundle;
    crate::model::apply_thinking_display(&mut stream_options, config.thinking_display);
    crate::model::apply_verbosity(&mut stream_options, config.verbosity);
    ModelConfig {
        provider,
        model_info,
        stream_options,
        thinking,
        thinking_display: config.thinking_display,
        speed,
        model_key,
    }
}

pub(crate) fn resolve_model_defaults(
    config: &Config,
    registry: &ModelRegistry,
    auth: &AuthStorage,
) -> Result<ModelConfig> {
    let speed = crate::model::speed_from_config(config.speed.as_ref());
    let bundle = crate::model::resolve(
        registry,
        auth,
        &ModelSelection {
            api: config.model_api.clone(),
            name: config.model_name.clone(),
            url: config.model_url.clone(),
        },
        speed.clone(),
    )?;
    let key = (
        bundle.model_info.provider.clone(),
        bundle.model_info.id.clone(),
    );
    Ok(build_model_config(
        config,
        bundle,
        key,
        crate::model::default_thinking_from_config(config.thinking),
        speed,
    ))
}

/// Resolve the process's initial run config from CLI args, config, and
/// the credential store, plus the resume-time [`RestoreContext`] the
/// registry path needs (`None` on the scripted path).
///
/// The scripted path keeps the `--scripted` fake provider and never
/// restores session settings. The registry path goes through the model
/// registry so the binary owns provider dispatch, API-key resolution,
/// and speed-driven headers. Both apply the CLI > env > config
/// model-selection precedence through [`ModelSelection`].
/// The caller supplies the registry snapshot used by this startup.
pub fn build_initial_run_config(
    args: &Args,
    config: &Config,
    auth: &AuthStorage,
    thinking: Option<ThinkingConfig>,
    speed: Option<Speed>,
    registry: Arc<ModelRegistry>,
) -> Result<(RunConfigSnapshot, Option<RestoreContext>)> {
    let selection = ModelSelection::merge(args, config);
    let main = if let Some(name) = &args.scripted {
        let scripted = crate::scripted::resolve_or_explain(name)?;
        let key = (
            selection.provider_id()?.to_string(),
            scripted.model_info.id.clone(),
        );
        build_model_config(
            config,
            ResolvedModel {
                provider: scripted.provider,
                model_info: scripted.model_info,
                stream_options: StreamOptions::default(),
            },
            key,
            thinking,
            speed.clone(),
        )
    } else {
        let bundle = crate::model::resolve(&registry, auth, &selection, speed.clone())
            .context("failed to resolve model from registry")?;
        let key = (
            bundle.model_info.provider.clone(),
            bundle.model_info.id.clone(),
        );
        build_model_config(config, bundle, key, thinking, speed.clone())
    };
    let oracle = resolve_model_defaults(&crate::oracle::defaults(config), &registry, auth)
        .context("failed to resolve Oracle model from registry")?;
    let mut run = RunConfigSnapshot {
        main,
        oracle,
        accounts: Default::default(),
        session_id: None,
        tasks_dir: None,
    };
    run.set_speed(speed);
    run.bind_accounts(auth);
    let restore = args.scripted.is_none().then(|| RestoreContext {
        registry,
        auth: auth.clone(),
    });
    Ok((run, restore))
}

/// Project a [`ThinkingConfig`] onto the wire-level [`ThinkingLevel`]
/// for validation against a model's effort vocabulary. One-to-one,
/// mirroring the projection the agent applies before each inference.
pub fn thinking_level_for(level: &ThinkingConfig) -> ThinkingLevel {
    match level {
        ThinkingConfig::Minimal => ThinkingLevel::Minimal,
        ThinkingConfig::Low => ThinkingLevel::Low,
        ThinkingConfig::Medium => ThinkingLevel::Medium,
        ThinkingConfig::High => ThinkingLevel::High,
        ThinkingConfig::XHigh => ThinkingLevel::XHigh,
        ThinkingConfig::Max => ThinkingLevel::Max,
    }
}

/// Write a resumed session's recorded settings back into the shared
/// run config, per the resume precedence: what the log holds wins over
/// the current defaults. An axis the log doesn't record keeps the
/// current value. Returns the user-facing notices describing what was
/// restored or why a recorded value was kept out.
///
/// Speed is restored first because the model bundle rebuilds below
/// stamp speed-derived headers. Auth is deliberately not checked: key
/// resolution is lazy (see `crate::model`), so an uncredentialed
/// restored provider surfaces at the next turn, where the user can
/// open the login picker from the command palette.
pub(crate) fn restore_session_settings(
    run_config: &Arc<StdMutex<RunConfigSnapshot>>,
    settings: &aj_session::SessionSettings,
    restore: &RestoreContext,
) -> Vec<String> {
    let mut run = run_config.lock().expect("run config mutex poisoned");
    run.accounts.replace(settings.accounts.clone());
    let mut notices = restore_model_settings(&mut run.main, settings, restore);
    let mut oracle_settings = settings.oracle();
    oracle_settings.speed = settings.speed.clone();
    notices.extend(
        restore_model_settings(&mut run.oracle, &oracle_settings, restore)
            .into_iter()
            .map(|notice| format!("Oracle: {notice}")),
    );
    let speed = run.main.speed.clone();
    run.set_speed(speed);
    notices.extend(crate::settings::speed_fallback_notices(&run));
    run.bind_accounts(&restore.auth);
    notices
}

/// Write one agent's recorded model, thinking, speed and verbosity into
/// `cfg`, as [`restore_session_settings`] describes, and return the notices.
pub(crate) fn restore_model_settings(
    cfg: &mut ModelConfig,
    settings: &aj_session::SessionSettings,
    restore: &RestoreContext,
) -> Vec<String> {
    let mut notices = Vec::new();
    // Speed. `None` and `Some(Standard)` are equivalent on the wire,
    // so changes are tracked by canonical name.
    let prior_speed_name = speed_name(cfg.speed.as_ref()).to_string();
    let prior_verbosity = cfg.stream_options.verbosity;
    if let Some(s) = settings.speed.as_deref() {
        match aj_models::speed_from_name(s) {
            Some(speed) => cfg.speed = speed,
            None => notices.push(format!(
                "Session recorded invalid speed {s:?}; keeping {prior_speed_name}."
            )),
        }
    }

    // Model. Skipped when the entry matches the active bundle, except
    // that a restored speed still needs the bundle's headers rebuilt to
    // match.
    let model_changed = settings.model.as_ref().is_some_and(|(prov, id)| {
        (prov.as_str(), id.as_str()) != (&*cfg.model_key.0, &*cfg.model_key.1)
    });
    if model_changed {
        let (prov, id) = settings.model.as_ref().expect("checked above");
        let resolved = restore
            .registry
            .get(prov, id)
            .cloned()
            .context("not in the model catalog")
            .and_then(|info| crate::model::from_model_info(&restore.auth, info, cfg.speed.clone()));
        match resolved {
            Ok(resolved) => {
                let name = resolved.model_info.name.clone();
                cfg.provider = resolved.provider;
                cfg.model_info = resolved.model_info;
                cfg.stream_options = resolved.stream_options;
                let display = cfg.thinking_display;
                crate::model::apply_thinking_display(&mut cfg.stream_options, display);
                cfg.stream_options.verbosity = prior_verbosity;
                cfg.model_key = (prov.clone(), id.clone());
                notices.push(format!("Restored model {name} ({prov}/{id}) from session."));
            }
            Err(err) => {
                tracing::warn!("could not restore session model {prov}/{id}: {err:#}");
                notices.push(format!(
                    "Session used {prov}/{id}, which is not available; continuing with {}/{}.",
                    cfg.model_key.0, cfg.model_key.1
                ));
            }
        }
    } else if speed_name(cfg.speed.as_ref()) != prior_speed_name {
        // Same model, different speed: rebuild the bundle so the
        // stream options carry the restored speed's headers.
        match crate::model::from_model_info(
            &restore.auth,
            (*cfg.model_info).clone(),
            cfg.speed.clone(),
        ) {
            Ok(resolved) => {
                cfg.provider = resolved.provider;
                cfg.model_info = resolved.model_info;
                cfg.stream_options = resolved.stream_options;
                let display = cfg.thinking_display;
                crate::model::apply_thinking_display(&mut cfg.stream_options, display);
                cfg.stream_options.verbosity = prior_verbosity;
            }
            Err(err) => {
                tracing::warn!("could not rebuild bundle for restored speed: {err:#}");
                notices.push(format!(
                    "Couldn't apply the session's recorded speed: {err:#}"
                ));
            }
        }
    }

    // A missing recorded model retains the fallback bundle, including its provider.
    // Its inference options must still agree with the restored speed identity.
    cfg.stream_options.speed = cfg.speed.clone();

    // Verbosity, re-applied onto the (possibly just-rebuilt) stream
    // options. A recorded value wins over the config default; an
    // unknown string keeps the current value rather than guessing.
    if let Some(verbosity_str) = settings.verbosity.as_deref() {
        let current = verbosity_name(cfg.stream_options.verbosity);
        match verbosity_from_name(verbosity_str) {
            Some(v) => cfg.stream_options.verbosity = v,
            None => notices.push(format!(
                "Session recorded unknown verbosity {verbosity_str:?}; keeping {current}."
            )),
        }
    }

    // Thinking: apply the recorded level verbatim. It was recorded
    // alongside its model, so it is normally valid for the restored
    // model. A mismatch (e.g. the recorded model is gone and a different
    // one was picked) surfaces at the next turn's validation rather than
    // being silently substituted here.
    if let Some(level_str) = settings.thinking.as_deref() {
        let current = thinking_config_name(cfg.thinking.as_ref());
        match thinking_config_from_name(level_str) {
            None => notices.push(format!(
                "Session recorded unknown thinking effort {level_str:?}; keeping {current}."
            )),
            Some(level) => cfg.thinking = level,
        }
    }

    notices
}

/// The builtin-tool construction options `config` selects.
pub(crate) fn builtin_tool_options(
    config: &Config,
    tasks_dir: Option<&std::path::Path>,
) -> BuiltinToolOptions {
    BuiltinToolOptions {
        image_auto_resize: config.image_auto_resize,
        bash_rtk: config.bash_rtk,
        spill_dir: config.spill_dir.as_ref().map(PathBuf::from),
        // A configured spill directory holds background tasks' files too.
        // Otherwise they go beside the session's database
        // (`ProjectSessions::tasks_dir`), not into the temp directory: a
        // task can outlive this process. The directory comes from the
        // store and never from the home directory, so a host on another
        // store, a test's for example, leaves the user's files alone.
        task_dir: match config.spill_dir {
            Some(_) => None,
            None => tasks_dir.map(PathBuf::from),
        },
    }
}

/// Delete the output and exit files of commands that are older than 30
/// days, in the directory `config` has commands write them to. The files
/// of a task with a record in any session of the database stay. Every
/// open and every create calls this, so the directory needs no timer.
///
/// Returns at once: the sweep runs on a thread of its own, so an open does
/// not wait for a large directory. Nothing depends on the outcome. A
/// failure is logged, and the next open tries again.
pub(crate) fn sweep_task_files_in(config: &Config, persistence: &ProjectSessions, cwd: &Path) {
    let options = builtin_tool_options_in(config, Some(&persistence.tasks_dir()), cwd);
    let Some(dir) = options.task_dir.or(options.spill_dir) else {
        return;
    };
    let persistence = persistence.clone();
    let sweep = move || {
        // Without the records nothing says which files are still needed.
        let swept = persistence
            .task_records()
            .map_err(anyhow::Error::from)
            .and_then(|tasks| {
                let recorded: Vec<_> = tasks
                    .into_iter()
                    .map(|(_, _, task)| task.output_path)
                    .collect();
                Ok(aj_tools::tools::bash::sweep_task_files(&dir, &recorded)?)
            });
        if let Err(error) = swept {
            tracing::warn!("could not remove old task output in {dir:?}: {error:#}");
        }
    };
    let spawned = std::thread::Builder::new()
        .name("aj-task-sweep".into())
        .spawn(sweep);
    if let Err(error) = spawned {
        tracing::warn!("could not start the sweep of old task output: {error}");
    }
}

/// What a fresh agent is built from, read before the agent exists: the
/// system prompt of a new log is assembled from it, and the agent is built
/// on the journal of that log ([`build_agent`]). The [`AgentEnv`] also
/// serves a startup context notice, the footer, and editor autocomplete.
pub struct AgentParts {
    pub tools: Vec<ErasedToolDefinition>,
    pub env: AgentEnv,
    /// Whether the active tools include `read_file`. Skills are
    /// progressive disclosure reachable only with that tool, so this
    /// gates the skills listing in the assembled system prompt.
    pub include_skills: bool,
}

/// Resolve the tools and environment of a fresh agent from the persisted
/// config and a resolved provider bundle.
///
/// The [`AgentEnv`] is read fresh, so a new session picks up
/// edits to AGENTS.md files, a system prompt override, and the current date.
/// Skill-discovery diagnostics ride on the returned `env`. The caller
/// decides how to surface them.
pub fn agent_parts(config: &Config, run: &RunConfigSnapshot) -> AgentParts {
    let env = AgentEnv::new(SYSTEM_PROMPT, &config.disabled_skills);
    parts_with_env(config, run, env)
}

/// Session runtimes always use the selected user thread's directory.
pub(crate) fn agent_parts_in(
    config: &Config,
    run: &RunConfigSnapshot,
    working_directory: PathBuf,
) -> AgentParts {
    let env = AgentEnv::new_in(working_directory, SYSTEM_PROMPT, &config.disabled_skills);
    parts_with_env(config, run, env)
}

fn builtin_tool_options_in(
    config: &Config,
    tasks_dir: Option<&Path>,
    cwd: &Path,
) -> BuiltinToolOptions {
    let mut options = builtin_tool_options(config, tasks_dir);
    options.spill_dir = options.spill_dir.map(|dir| cwd.join(dir));
    options
}

fn parts_with_env(config: &Config, run: &RunConfigSnapshot, env: AgentEnv) -> AgentParts {
    let mut tools = builtin_tools_for_model(
        &builtin_tool_options_in(config, run.tasks_dir.as_deref(), &env.working_directory),
        &config.disabled_tools,
        &run.main.model_info,
    );
    crate::oracle::configure_tool(&mut tools, config, run);
    let include_skills = tools.iter().any(|tool| tool.name == "read_file");
    AgentParts {
        tools,
        env,
        include_skills,
    }
}

/// Construct a fresh, not-yet-shared [`Agent`] with `tools`, rooted at
/// `working_directory` (see [`agent_parts`]). It stores through `store`
/// and keeps its tasks in `task_registry`, the session's.
///
/// `thinking`/`speed` come from the caller's run-config snapshot
/// rather than from `config`, so the agent uses the session's runtime
/// settings.
pub fn build_agent(
    config: &Config,
    run: &RunConfigSnapshot,
    tools: Vec<ErasedToolDefinition>,
    working_directory: PathBuf,
    store: Arc<dyn SessionStore>,
    task_registry: TaskRegistry,
) -> Agent {
    let mut agent = Agent::with_provider(
        working_directory,
        tools,
        config.disabled_tools.clone(),
        Arc::clone(&run.main.provider),
        Arc::clone(&run.main.model_info),
        run.main.stream_options.clone(),
        // Set below from the resolved snapshot value rather than
        // passed through here, so it stays in lockstep with `speed`.
        None,
        store,
        task_registry,
    );
    agent.set_notification_presenter(aj_tools::present_notification);
    agent.set_block_images(config.image_block);
    agent.set_default_thinking(run.main.thinking.clone());
    agent.set_speed(run.main.speed.clone());
    agent.set_code_mode(config.code_mode);
    agent
}

/// Whether a session is freshly created or resumed from disk. The
/// mode-agnostic counterpart to the interactive `SessionSpec`, which
/// additionally carries the header-notice wording.
pub enum SessionSource {
    Create {
        session_env: Option<BTreeMap<String, String>>,
    },
    Resume {
        session_id: String,
    },
}

impl SessionSource {
    fn is_resume(&self) -> bool {
        matches!(self, SessionSource::Resume { .. })
    }

    pub fn creation_env(&self) -> Option<&BTreeMap<String, String>> {
        match self {
            SessionSource::Create { session_env } => session_env.as_ref(),
            SessionSource::Resume { .. } => None,
        }
    }
}

/// A resolved session log plus the agent seed material derived
/// from it.
pub struct PreparedLog {
    /// The opened log, not yet shared behind an `Arc<Mutex<_>>`. The
    /// caller still mutates it (system-prompt freeze via
    /// [`freeze_system_prompt`]) before it is given to a journal.
    pub log: SessionLog,
    /// The settled session: what the last host left, as a live session
    /// holds it (see [`crate::recovery::recover`]). Empty for a fresh log.
    pub recovered: Recovered,
    /// Notices from resume-time settings restoration (what was
    /// restored, or why a recorded value was kept out). Empty unless
    /// resuming with a [`RestoreContext`].
    pub restore_notices: Vec<String>,
    /// Initial overlay from creation or the resumed log's selected branch.
    /// `None` differs from a recorded empty map.
    pub session_env: Option<BTreeMap<String, String>>,
}

/// Resolve the log for `source`, settle what its last host left
/// ([`crate::recovery::recover`]), and (on a resume with a
/// [`RestoreContext`]) restore the recorded settings into `run_config`.
///
/// The caller holds the session's lock for recovery writes. On error nothing
/// is shared or installed.
pub fn prepare_log(
    persistence: &ProjectSessions,
    source: &SessionSource,
    run_config: &Arc<StdMutex<RunConfigSnapshot>>,
    restore: Option<&RestoreContext>,
) -> Result<PreparedLog> {
    let mut log = match source {
        SessionSource::Create { .. } => {
            SessionLog::create(persistence).context("failed to create a fresh session log")?
        }
        SessionSource::Resume { session_id, .. } => SessionLog::resume(persistence, session_id)
            .with_context(|| format!("failed to resume session {session_id}"))?,
    };
    let mut restore_notices = Vec::new();
    let mut recovered = Recovered::default();
    if source.is_resume() {
        recovered = crate::recovery::recover(&mut log)?;
        let settings = &recovered.main.settings;
        if log.head().is_some() {
            run_config
                .lock()
                .expect("run config mutex poisoned")
                .accounts
                .replace(settings.accounts.clone());
            if let Some(restore) = restore {
                restore_notices = restore_session_settings(run_config, settings, restore);
            }
        }
    }

    // Restoring settings can replace the whole model bundle. Stamp the
    // selected thread afterwards. A draft has no identity until first input.
    {
        let mut cfg = run_config.lock().expect("run config mutex poisoned");
        cfg.set_thread_identity(log.current_branch_id().map(|id| id.to_string()));
        cfg.tasks_dir = Some(persistence.tasks_dir());
    }

    if !source.is_resume() {
        restore_notices.extend(crate::settings::speed_fallback_notices(
            &run_config.lock().expect("run config mutex poisoned"),
        ));
    }
    let session_env = match source {
        SessionSource::Create { session_env } => session_env.clone(),
        SessionSource::Resume { .. } => recovered.session_env.clone(),
    };

    Ok(PreparedLog {
        log,
        recovered,
        restore_notices,
        session_env,
    })
}

pub use crate::recovery::TURN_INTERRUPTED_NOTICE;

/// Resolve the session's system prompt, which its agent is seeded with.
///
/// A brand-new log gets the freshly-assembled prompt frozen as its
/// root entry, followed by the initial settings entry so a later
/// resume can restore the model/thinking/speed even if the defaults
/// change in between. A resume reuses the persisted prompt verbatim
/// (cache-warm) and leaves the log untouched.
pub fn freeze_system_prompt(
    log: &mut SessionLog,
    env: &AgentEnv,
    include_skills: bool,
    creation_env: Option<&BTreeMap<String, String>>,
    run: &RunConfigSnapshot,
) -> Result<String> {
    let system_prompt = if let Some(persisted) = log.system_prompt()? {
        persisted
    } else {
        let assembled = crate::system_prompt::assemble_system_prompt(env, include_skills);
        if log.is_empty() {
            log.set_system_prompt(assembled.clone())?;
            if let Some(session_env) = creation_env {
                log.append(
                    AgentId::Main,
                    LogEntryKind::EnvChange {
                        env: session_env.clone(),
                    },
                )?;
            }
            // Recorded beside the prompt it describes, so the listing the
            // user sees at the top of the session stays true to the prompt
            // the model runs with, whatever happens to the files on disk.
            log.append(
                AgentId::Main,
                LogEntryKind::Context {
                    context: crate::notices::session_context(env),
                },
            )?;
            log.append(
                AgentId::Main,
                LogEntryKind::ModelChange {
                    provider: run.main.model_key.0.to_string(),
                    model_id: run.main.model_key.1.to_string(),
                    context_window: run.main.model_info.context_window,
                },
            )?;
            log.append(
                AgentId::Main,
                LogEntryKind::ThinkingChange {
                    level: thinking_config_name(run.main.thinking.as_ref()).to_string(),
                },
            )?;
            log.append(
                AgentId::Main,
                LogEntryKind::SpeedChange {
                    speed: speed_name(run.main.speed.as_ref()).to_string(),
                },
            )?;
            log.append(
                AgentId::Main,
                LogEntryKind::VerbosityChange {
                    verbosity: verbosity_name(run.main.stream_options.verbosity).to_string(),
                },
            )?;
            let oracle = &run.oracle;
            log.append(
                AgentId::Main,
                LogEntryKind::OracleModelChange {
                    provider: oracle.model_key.0.to_string(),
                    model_id: oracle.model_key.1.to_string(),
                },
            )?;
            log.append(
                AgentId::Main,
                LogEntryKind::OracleThinkingChange {
                    level: thinking_config_name(oracle.thinking.as_ref()).to_string(),
                },
            )?;
            log.append(
                AgentId::Main,
                LogEntryKind::OracleVerbosityChange {
                    verbosity: verbosity_name(oracle.stream_options.verbosity).to_string(),
                },
            )?;
        }
        assembled
    };
    Ok(system_prompt)
}

#[cfg(test)]
mod tests {
    use aj_conf::ConfigLayer;
    use tempfile::TempDir;

    use super::*;

    fn empty_auth(dir: &TempDir) -> AuthStorage {
        AuthStorage::new(dir.path().join("auth.json"))
    }

    /// The stock configuration: nothing stated anywhere, so a composed host
    /// takes its defaults and the test measures only what it sets.
    fn layers() -> ConfigLayers {
        ConfigLayers {
            user: Config::default(),
            project: ConfigLayer::default(),
            project_path: None,
            writes: Default::default(),
        }
    }

    /// The spill directory reaches tool construction as a path, and stays
    /// unset when the config leaves it unset so bash falls back to the ambient
    /// temp directory.
    #[test]
    fn the_spill_directory_reaches_tool_construction() {
        assert_eq!(
            builtin_tool_options(&Config::default(), None).spill_dir,
            None,
            "unset means the ambient temp directory, not a path of our choosing",
        );

        let config = Config {
            spill_dir: Some("/var/tmp/aj-spill".to_string()),
            ..Config::default()
        };
        assert_eq!(
            builtin_tool_options(&config, None).spill_dir,
            Some(PathBuf::from("/var/tmp/aj-spill")),
        );
    }

    #[test]
    fn relative_spills_use_the_thread_directory_not_the_process_or_store() {
        let config = Config {
            spill_dir: Some("logs".into()),
            ..Config::default()
        };
        for dir in [Path::new("/one"), Path::new("/two/subdir")] {
            let options = builtin_tool_options_in(&config, Some(Path::new("/tasks")), dir);
            assert_eq!(options.spill_dir, Some(dir.join("logs")));
            assert!(options.task_dir.is_none());
        }
    }

    /// Background tasks write where the session's store says, or into a
    /// configured spill directory. Nothing is ever taken from the home
    /// directory: a host on a store of its own leaves the user's files
    /// alone.
    #[test]
    fn the_task_directory_comes_from_the_store_and_never_from_home() {
        let store = std::path::Path::new("/somewhere/else/tasks");
        let plain = Config::default();
        assert_eq!(builtin_tool_options(&plain, None).task_dir, None);
        assert_eq!(
            builtin_tool_options(&plain, Some(store)).task_dir,
            Some(store.to_path_buf()),
        );
        let spilling = Config {
            spill_dir: Some("/var/tmp/aj-spill".to_string()),
            ..Config::default()
        };
        assert_eq!(builtin_tool_options(&spilling, Some(store)).task_dir, None);
    }

    /// `--name` reaches the host a run composes, which is the only path it
    /// travels: nothing else in a run carries it, and a host that never got it
    /// answers with a derived name that reads plausibly enough to hide the
    /// break until someone reads the sidebar.
    ///
    /// A name the wire would not carry stops the composition rather than
    /// being dropped on the way, so the operator hears about it instead of
    /// wondering why their host is labelled by its directory.
    #[tokio::test]
    async fn the_name_flag_reaches_the_composed_host() {
        let dir = TempDir::new().expect("tempdir");
        let persistence = ProjectSessions::new(dir.path().join("sessions"));
        let compose =
            |args: &Args| compose_host(args, layers(), &empty_auth(&dir), &persistence, None);

        let illegal =
            Args::parse_from(["aj", "--scripted", "streaming-text", "--name", "two\nlines"]);
        let err = compose(&illegal).err().expect("an illegal name is refused");
        assert!(err.to_string().contains("--name"), "got {err}");

        let named = Args::parse_from([
            "aj",
            "--scripted",
            "streaming-text",
            "--name",
            "the-fleet-host",
        ]);
        let composed = compose(&named).expect("compose a host");
        assert_eq!(
            composed.host.hello().name.as_deref(),
            Some("the-fleet-host"),
        );
        composed.host.shutdown().await;
    }

    #[tokio::test]
    async fn scripted_host_uses_a_persisted_model_for_later_sessions() {
        let dir = TempDir::new().expect("tempdir");
        let persistence = ProjectSessions::new(dir.path().join("sessions"));
        let layers = ConfigLayers {
            user: Config::default(),
            project: ConfigLayer::default(),
            project_path: Some(dir.path().join("project-config.toml")),
            writes: Default::default(),
        };
        let args = Args::parse_from(["aj", "--scripted", "streaming-text"]);
        let composed = compose_host(&args, layers, &empty_auth(&dir), &persistence, None)
            .expect("compose scripted host");
        let first = composed.host.create().await.expect("first session");
        let selected = composed
            .catalog
            .iter()
            .find(|model| model.provider == "openai-codex")
            .cloned()
            .expect("an installed model the host can resolve");

        composed
            .host
            .command(
                &first,
                crate::host::Command::Settings(crate::host::SettingsChange {
                    agent: AgentId::Main,
                    persist: crate::settings::PersistAction::ProjectSet,
                    axis: crate::host::SettingsAxis::Model(selected.clone()),
                }),
            )
            .await
            .expect("persist model default");
        let second = composed.host.create().await.expect("second session");
        let handles = composed
            .host
            .local_handles(&second)
            .await
            .expect("second session handles");
        assert_eq!(
            handles.run_config.lock().unwrap().main.model_key,
            (selected.provider, selected.id)
        );
        composed.host.shutdown().await;
    }

    #[test]
    fn scripted_launch_model_overrides_still_outrank_persisted_defaults() {
        let registry = Arc::new(ModelRegistry::load(None));
        let dir = TempDir::new().expect("tempdir");
        let args = Args::parse_from([
            "aj",
            "--scripted",
            "streaming-text",
            "--model-api",
            "openai-codex",
            "--model-name",
            "gpt-5.5",
        ]);
        let auth = empty_auth(&dir);
        let mut config = Config::default();
        let thinking = resolve_thinking(&args, &config).expect("thinking");
        let speed = resolve_speed(&args, &config).expect("speed");
        let (startup, _restore) = build_initial_run_config(
            &args,
            &config,
            &auth,
            thinking,
            speed.clone(),
            Arc::clone(&registry),
        )
        .expect("scripted startup run config");
        let startup_key = startup.main.model_key.clone();
        let defaults = RunConfigDefaults::layered(&args, &config, startup, speed, &auth, registry);

        config.model_api = Some("anthropic".to_string());
        config.model_name = Some("claude-opus-5".to_string());
        let run = defaults.resolve(&config, &auth).expect("scripted defaults");
        assert_eq!(run.main.model_key, startup_key);
    }

    /// The scripted path applies the CLI > config provider-id
    /// precedence to `model_key.0` even though it does no registry
    /// lookup, and never produces a `RestoreContext`.
    #[test]
    fn scripted_run_config_uses_merged_provider_id() {
        let registry = Arc::new(ModelRegistry::load(None));
        let dir = TempDir::new().expect("tempdir");
        let args = Args::parse_from([
            "aj",
            "--scripted",
            "streaming-text",
            "--model-api",
            "openai",
        ]);
        let (run_config, restore) = build_initial_run_config(
            &args,
            &Config::default(),
            &empty_auth(&dir),
            None,
            None,
            Arc::clone(&registry),
        )
        .expect("scripted run config");
        assert!(restore.is_none(), "scripted path never restores settings");
        assert_eq!(run_config.main.model_key.0, "openai");
        assert_eq!(run_config.main.model_key.1, "scripted/streaming-text");
    }

    #[test]
    fn scripted_run_config_defaults_provider_id_when_unset() {
        let registry = Arc::new(ModelRegistry::load(None));
        let dir = TempDir::new().expect("tempdir");
        let args = Args::parse_from(["aj", "--scripted", "streaming-text"]);
        let (run_config, _restore) = build_initial_run_config(
            &args,
            &Config::default(),
            &empty_auth(&dir),
            None,
            None,
            Arc::clone(&registry),
        )
        .expect("scripted run config");
        assert_eq!(
            run_config.main.model_key.0,
            Config::default().model_api.expect("default provider")
        );
    }

    #[test]
    fn supplied_registry_resolves_startup_defaults_and_restore_models() {
        use aj_models::registry::{CATALOG_SCHEMA_VERSION, Catalog, OverridesFile};

        let models = ["supplied-main", "supplied-oracle"]
            .map(|id| ModelInfo {
                id: id.into(),
                name: id.into(),
                provider: "openai".into(),
                api: "openai-responses".into(),
                base_url: "https://supplied.invalid/v1".into(),
                ..crate::test_support::scripted_model_info()
            })
            .to_vec();
        let registry = Arc::new(ModelRegistry::from_catalog_with_overrides(
            Catalog {
                schema_version: CATALOG_SCHEMA_VERSION,
                updated_at: 0,
                source: "supplied fixture".into(),
                models,
            },
            OverridesFile { overrides: vec![] },
            "supplied fixture",
        ));
        let dir = TempDir::new().expect("tempdir");
        let auth = empty_auth(&dir);
        let args = Args::parse_from([
            "aj",
            "--model-api",
            "openai",
            "--model-name",
            "supplied-main",
        ]);
        let config = Config {
            model_api: Some("openai".into()),
            model_name: Some("supplied-main".into()),
            thinking: Some(ConfigThinkingLevel::Off),
            oracle_model_api: Some("openai".into()),
            oracle_model_name: Some("supplied-oracle".into()),
            oracle_thinking: Some(ConfigThinkingLevel::Off),
            ..Config::default()
        };
        let (startup, restore) =
            build_initial_run_config(&args, &config, &auth, None, None, Arc::clone(&registry))
                .expect("supplied startup models resolve");
        let catalog = crate::commands::model_catalog(&registry);
        let defaults =
            RunConfigDefaults::layered(&args, &config, startup.clone(), None, &auth, registry);
        let session = defaults.resolve(&config, &auth).expect("session defaults");
        let restore = restore.expect("registry-backed startup restores settings");
        for run in [startup, session] {
            for (role, id) in [
                (&run.main, "supplied-main"),
                (&run.oracle, "supplied-oracle"),
            ] {
                assert_eq!(role.model_key, ("openai".into(), id.into()));
                assert_eq!(role.model_info.base_url, "https://supplied.invalid/v1");
                let exposed = catalog.iter().find(|model| model.id == id).unwrap();
                let restored = restore.registry.get("openai", id).unwrap();
                let selected = serde_json::to_value(role.model_info.as_ref()).unwrap();
                assert_eq!(serde_json::to_value(exposed).unwrap(), selected);
                assert_eq!(serde_json::to_value(restored).unwrap(), selected);
            }
        }
    }

    #[test]
    fn startup_and_new_sessions_resolve_independent_role_defaults() {
        let registry = Arc::new(ModelRegistry::load(None));
        let dir = TempDir::new().expect("tempdir");
        let auth = empty_auth(&dir);
        let args = Args::parse_from(["aj"]);
        let config = Config::default();
        let (startup, _restore) =
            build_initial_run_config(&args, &config, &auth, None, None, Arc::clone(&registry))
                .expect("built-in defaults resolve");
        let defaults =
            RunConfigDefaults::layered(&args, &config, startup.clone(), None, &auth, registry);
        let session = defaults.resolve(&config, &auth).expect("session defaults");
        for run in [startup, session] {
            assert_eq!(
                run.main.model_key,
                ("anthropic".into(), "claude-opus-5".into())
            );
            assert_eq!(
                run.oracle.model_key,
                ("anthropic".into(), "claude-fable-5-2".into())
            );
        }
    }

    #[test]
    fn session_defaults_reresolve_live_config_but_freeze_model_url() {
        let registry = Arc::new(ModelRegistry::load(None));
        let dir = TempDir::new().expect("tempdir");
        let args = Args::parse_from(["aj"]);
        let mut config = Config {
            model_api: Some("openai-codex".to_string()),
            model_name: Some("gpt-5.5".to_string()),
            model_url: Some("https://startup.example/v1".to_string()),
            thinking: Some(ConfigThinkingLevel::Low),
            thinking_display: Some(ConfigThinkingDisplay::Summarized),
            speed: Some(ConfigSpeed::Standard),
            verbosity: Some(aj_conf::ConfigVerbosity::Low),
            oracle_model_url: Some("https://oracle-startup.example/v1".to_string()),
            ..Config::default()
        };
        let thinking = resolve_thinking(&args, &config).expect("thinking");
        let speed = resolve_speed(&args, &config).expect("speed");
        let (startup, _restore) = build_initial_run_config(
            &args,
            &config,
            &empty_auth(&dir),
            thinking,
            speed.clone(),
            Arc::clone(&registry),
        )
        .expect("startup run config");
        let oracle = startup.oracle.clone();
        assert_eq!(
            oracle.model_key,
            ("anthropic".into(), "claude-fable-5-2".into())
        );
        assert_eq!(oracle.thinking, Some(ThinkingConfig::XHigh));
        let auth = empty_auth(&dir);
        let defaults = RunConfigDefaults::layered(&args, &config, startup, speed, &auth, registry);

        config.model_name = Some("gpt-5.5".to_string());
        config.model_url = Some("https://later.example/v1".to_string());
        config.thinking = Some(ConfigThinkingLevel::High);
        config.thinking_display = Some(ConfigThinkingDisplay::Detailed);
        config.speed = Some(ConfigSpeed::Fast);
        config.verbosity = Some(aj_conf::ConfigVerbosity::High);
        let run = defaults.resolve(&config, &auth).expect("current defaults");

        assert_eq!(run.main.model_key.1, "gpt-5.5");
        assert_eq!(run.main.model_info.base_url, "https://startup.example/v1");
        assert_eq!(run.main.thinking, Some(ThinkingConfig::High));
        assert_eq!(
            run.main.thinking_display,
            Some(ConfigThinkingDisplay::Detailed)
        );
        assert_eq!(run.main.speed, Some(Speed::Fast));
        assert_eq!(verbosity_name(run.main.stream_options.verbosity), "high");
        assert_eq!(run.oracle.model_key, oracle.model_key);
        assert_eq!(run.oracle.thinking, oracle.thinking);
        assert_eq!(run.oracle.speed, run.main.speed);
        assert_eq!(
            run.oracle.stream_options.verbosity,
            oracle.stream_options.verbosity
        );

        config.oracle_model_api = Some("openai-codex".into());
        config.oracle_model_name = Some("gpt-5.5".into());
        config.oracle_model_url = Some("https://oracle-later.example/v1".into());
        config.oracle_thinking = Some(ConfigThinkingLevel::Medium);
        config.oracle_verbosity = Some(aj_conf::ConfigVerbosity::Medium);
        let changed = defaults.resolve(&config, &auth).expect("Oracle defaults");
        assert_eq!(changed.main.settings(), run.main.settings());
        assert_eq!(
            changed.oracle.model_key,
            ("openai-codex".into(), "gpt-5.5".into())
        );
        assert_eq!(
            changed.oracle.model_info.base_url,
            "https://oracle-startup.example/v1"
        );
        assert_eq!(changed.oracle.thinking, Some(ThinkingConfig::Medium));
        assert_eq!(changed.oracle.stream_options.speed, Some(Speed::Fast));
        assert_eq!(
            verbosity_name(changed.oracle.stream_options.verbosity),
            "medium"
        );
    }

    #[test]
    fn restored_threads_use_their_own_project_endpoints() {
        let dir = TempDir::new().unwrap();
        let auth = empty_auth(&dir);
        let registry = Arc::new(ModelRegistry::load(None));
        let args = Args::parse_from(["aj"]);
        let launch = Config {
            model_url: Some("https://launch.example/main".into()),
            oracle_model_url: Some("https://launch.example/oracle".into()),
            ..Config::default()
        };
        let (startup, restore) =
            build_initial_run_config(&args, &launch, &auth, None, None, Arc::clone(&registry))
                .unwrap();
        let defaults = RunConfigDefaults::layered(&args, &launch, startup, None, &auth, registry);
        let root = dir.path().join("project");
        let nested = root.join("subdir");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::create_dir(root.join(".git")).unwrap();
        std::fs::create_dir(root.join(".aj")).unwrap();
        let path = root.join(".aj/config.toml");
        assert_eq!(
            Config::project_config_file_path_in(&nested).as_ref(),
            Some(&path)
        );
        std::fs::write(
            &path,
            "model_url = 'https://other.example/main'\noracle_model_url = 'https://other.example/oracle'\n",
        )
        .unwrap();
        let (project, diagnostics) = Config::load_project_in(&nested);
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
        let config = project.overlay_onto(&Config::default());
        let run = defaults.resolve_in_project(&config, &auth).unwrap();
        let recorded = aj_session::SessionSettings {
            model: Some(run.main.model_key.clone()),
            oracle_model: Some(run.oracle.model_key.clone()),
            speed: Some("fast".into()),
            ..Default::default()
        };
        let snapshot = Arc::new(StdMutex::new(run));
        restore_session_settings(&snapshot, &recorded, restore.as_ref().unwrap());
        let run = snapshot.lock().unwrap();
        assert_eq!(run.main.model_info.base_url, "https://other.example/main");
        assert_eq!(
            run.oracle.model_info.base_url,
            "https://other.example/oracle"
        );

        let plain = defaults
            .resolve_in_project(&Config::default(), &auth)
            .unwrap();
        assert!(!plain.main.model_info.base_url.contains("launch.example"));
        assert!(!plain.oracle.model_info.base_url.contains("launch.example"));
    }

    #[test]
    fn launch_values_stay_above_later_config_defaults() {
        let registry = Arc::new(ModelRegistry::load(None));
        let dir = TempDir::new().expect("tempdir");
        let args = Args::parse_from([
            "aj",
            "--model-api",
            "openai-codex",
            "--model-name",
            "gpt-5.5",
            "--model-url",
            "https://launch.example/v1",
            "--thinking",
            "low",
            "--speed",
            "standard",
        ]);
        let mut config = Config::default();
        let thinking = resolve_thinking(&args, &config).expect("thinking");
        let speed = resolve_speed(&args, &config).expect("speed");
        let (startup, _restore) = build_initial_run_config(
            &args,
            &config,
            &empty_auth(&dir),
            thinking,
            speed.clone(),
            Arc::clone(&registry),
        )
        .expect("startup run config");
        let auth = empty_auth(&dir);
        let defaults = RunConfigDefaults::layered(&args, &config, startup, speed, &auth, registry);

        config.model_api = Some("anthropic".to_string());
        config.model_name = Some("claude-opus-5".to_string());
        config.model_url = Some("https://later.example/v1".to_string());
        config.thinking = Some(ConfigThinkingLevel::High);
        config.speed = Some(ConfigSpeed::Fast);
        let run = defaults
            .resolve(&config, &auth)
            .expect("launch-precedence defaults");

        assert_eq!(
            run.main.model_key,
            ("openai-codex".to_string(), "gpt-5.5".to_string())
        );
        assert_eq!(run.main.model_info.base_url, "https://launch.example/v1");
        assert_eq!(run.main.thinking, Some(ThinkingConfig::Low));
        assert_eq!(run.main.speed, Some(Speed::Standard));
        let secondary = defaults.resolve_in_project(&config, &auth).unwrap();
        assert_eq!(
            secondary.main.model_info.base_url,
            "https://launch.example/v1"
        );
    }

    #[test]
    fn partial_launch_model_overrides_merge_with_live_config_per_field() {
        let registry = Arc::new(ModelRegistry::load(None));
        let dir = TempDir::new().expect("tempdir");

        let args = Args::parse_from(["aj", "--model-api", "openai-codex"]);
        let mut config = Config {
            model_api: Some("anthropic".to_string()),
            model_name: Some("gpt-5.5".to_string()),
            ..Config::default()
        };
        let thinking = resolve_thinking(&args, &config).expect("thinking");
        let speed = resolve_speed(&args, &config).expect("speed");
        let (startup, _restore) = build_initial_run_config(
            &args,
            &config,
            &empty_auth(&dir),
            thinking,
            speed.clone(),
            Arc::clone(&registry),
        )
        .expect("startup run config");
        let auth = empty_auth(&dir);
        let defaults = RunConfigDefaults::layered(
            &args,
            &config,
            startup,
            speed,
            &auth,
            Arc::clone(&registry),
        );
        config.model_name = Some("gpt-5.5".to_string());
        let run = defaults
            .resolve(&config, &auth)
            .expect("provider launch override with live model name");
        assert_eq!(
            run.main.model_key,
            ("openai-codex".to_string(), "gpt-5.5".to_string())
        );

        let args = Args::parse_from(["aj", "--model-name", "gpt-5.5"]);
        let mut config = Config {
            model_api: Some("openai-codex".to_string()),
            ..Config::default()
        };
        let thinking = resolve_thinking(&args, &config).expect("thinking");
        let speed = resolve_speed(&args, &config).expect("speed");
        let (startup, _restore) = build_initial_run_config(
            &args,
            &config,
            &empty_auth(&dir),
            thinking,
            speed.clone(),
            Arc::clone(&registry),
        )
        .expect("startup run config");
        let auth = empty_auth(&dir);
        let defaults = RunConfigDefaults::layered(&args, &config, startup, speed, &auth, registry);
        config.model_api = Some("openai".to_string());
        let run = defaults
            .resolve(&config, &auth)
            .expect("model launch override with live provider");
        assert_eq!(
            run.main.model_key,
            ("openai".to_string(), "gpt-5.5".to_string())
        );
    }

    #[tokio::test]
    async fn resumed_threads_discover_their_own_directory_not_the_launch_directory() {
        use crate::session::{SessionCore, SessionEntry, SessionSpec};
        use aj_agent::message::AgentMessage;
        use aj_models::types::{Message, UserMessage};

        let dir = TempDir::new().unwrap();
        let project = dir.path().join("original");
        let skill = project.join(".aj/skills/project-only/SKILL.md");
        std::fs::create_dir_all(skill.parent().unwrap()).unwrap();
        std::fs::write(&skill, "---\ndescription: Project skill.\n---\n").unwrap();
        let instructions = project.join("AGENTS.md");
        std::fs::write(&instructions, "Local instructions").unwrap();
        let store = ProjectSessions::new(dir.path().join("sessions"));
        let mut log =
            SessionLog::create(&store.clone().with_working_directory(project.clone())).unwrap();
        let message = || LogEntryKind::Message {
            message: AgentMessage::wire(Message::User(UserMessage::text("hello"))),
        };
        let at = log.append(AgentId::Main, message()).unwrap().id;
        let fork = log.fork_branch(&at, vec![message()], None).unwrap();
        let session_id = log.session_id().to_owned();
        drop(log);

        let config = Config::default();
        let (run, _) = build_initial_run_config(
            &Args::parse_from(["aj", "--scripted", "streaming-text"]),
            &config,
            &empty_auth(&dir),
            None,
            None,
            Arc::new(ModelRegistry::load(None)),
        )
        .unwrap();
        let launch = store.with_working_directory(dir.path().to_path_buf());
        let (main, _) = SessionCore::build(
            &config,
            run.clone(),
            &launch,
            &SessionSpec::Resume {
                session_id,
                entry: SessionEntry::Startup,
            },
            None,
        )
        .unwrap();
        let log = SessionLog::resume_branch(&launch, &main.session_id, fork).unwrap();
        let ids = aj_agent::SubAgentIds::new(log.max_agent_id().unwrap_or_default());
        let log = Arc::new(tokio::sync::Mutex::new(log));
        let journal = aj_session::Journal::new(Arc::clone(&log));
        let sibling = SessionCore::build_branch(&config, run, log, journal, ids, None)
            .await
            .unwrap();
        for core in [&main, &sibling] {
            assert_eq!(core.env.working_directory, project);
            assert!(
                core.env
                    .context_files
                    .iter()
                    .any(|file| file.path == instructions)
            );
            assert!(core.env.skills.iter().any(|found| found.path == skill));
        }
    }

    #[test]
    fn a_draft_has_no_thread_identity_before_its_first_commit() {
        let registry = Arc::new(ModelRegistry::load(None));
        let dir = TempDir::new().expect("tempdir");
        let args = Args::parse_from(["aj", "--scripted", "streaming-text"]);
        let config = Config::default();
        let (run_config, _restore) = build_initial_run_config(
            &args,
            &config,
            &empty_auth(&dir),
            None,
            None,
            Arc::clone(&registry),
        )
        .expect("scripted run config");
        assert!(run_config.session_id.is_none());
        assert!(run_config.main.stream_options.session_id.is_none());

        let run_config = Arc::new(StdMutex::new(run_config));
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let prepared = prepare_log(
            &persistence,
            &SessionSource::Create { session_env: None },
            &run_config,
            None,
        )
        .expect("prepare log");

        assert!(prepared.log.current_branch_id().is_none());
        let cfg = run_config.lock().expect("run config mutex poisoned");
        assert!(cfg.session_id.is_none());
        assert!(cfg.main.stream_options.session_id.is_none());
        assert!(cfg.oracle.stream_options.session_id.is_none());
    }

    /// The CLI value outranks config and `off` means no reasoning request,
    /// rather than a synthetic thinking configuration.
    #[test]
    fn thinking_resolution_prefers_the_cli_and_collapses_off_to_none() {
        let config = Config {
            thinking: Some(aj_conf::ConfigThinkingLevel::High),
            ..Config::default()
        };
        let overridden = Args::parse_from(["aj", "--thinking", "off"]);
        assert_eq!(
            resolve_thinking(&overridden, &config).expect("resolve thinking"),
            None,
        );

        let inherited = Args::parse_from(["aj"]);
        assert!(
            inherited.thinking.is_none(),
            "the config-fallback fixture inherited AJ_THINKING and measures nothing",
        );
        assert_eq!(
            resolve_thinking(&inherited, &config).expect("resolve thinking"),
            Some(ThinkingConfig::High),
        );
    }
}

/// A composed session host plus the shared handles a frontend's settings
/// surfaces mutate alongside it.
///
/// One composition path serves every mode: the interactive shell, the
/// server it embeds for `--listen`, and headless `aj serve`. They differ in
/// what they wrap around the host, never in how the host is built, which is
/// what keeps a local shell and a remote client peers over one host rather
/// than two differently-configured ones.
pub struct ComposedHost {
    pub host: SessionHost,
    /// The effective config every session reads, shared so a settings
    /// change is visible to the whole process.
    pub config: Arc<StdMutex<Config>>,
    /// The user and project layers behind `config`, which the settings
    /// windows edit and persist.
    pub layers: Arc<StdMutex<ConfigLayers>>,
    pub catalog: Arc<Vec<ModelInfo>>,
}

/// Resolve the thinking effort this run starts at: the CLI flag (including its
/// environment backing), else the effective config. `off` becomes `None`.
pub fn resolve_thinking(args: &Args, config: &Config) -> Result<Option<ThinkingConfig>> {
    Ok(crate::model::default_thinking_from_config(
        args.thinking.or(config.thinking),
    ))
}

/// Resolve the inference speed this run starts at: the CLI flag, else the
/// effective config.
pub fn resolve_speed(args: &Args, config: &Config) -> Result<Option<Speed>> {
    let configured = match args.speed.as_deref() {
        Some(name) => Some(name.parse::<ConfigSpeed>().map_err(anyhow::Error::msg)?),
        None => config.speed.clone(),
    };
    Ok(crate::model::speed_from_config(configured.as_ref()))
}

/// Compose the session host for `layers`' working directory.
///
/// `idle_grace` is how long the host holds an idle, unattached session before
/// releasing it. `None` takes the host's own default, which is what a real run
/// wants, and a test that cannot wait one out passes its own.
pub fn compose_host(
    args: &Args,
    layers: ConfigLayers,
    auth: &AuthStorage,
    persistence: &ProjectSessions,
    idle_grace: Option<std::time::Duration>,
) -> Result<ComposedHost> {
    let config = layers.effective();
    let thinking = resolve_thinking(args, &config)?;
    let speed = resolve_speed(args, &config)?;
    let name = args
        .host_name()
        .map_err(|err| anyhow::anyhow!("--name: {err}"))?;
    let registry = Arc::new(ModelRegistry::try_load(aj_conf::aj_home().as_deref())?);
    let (run_config, restore) = build_initial_run_config(
        args,
        &config,
        auth,
        thinking,
        speed.clone(),
        Arc::clone(&registry),
    )?;
    let catalog = crate::commands::model_catalog(&registry);
    let defaults = RunConfigDefaults::layered(args, &config, run_config, speed, auth, registry);
    let config = Arc::new(StdMutex::new(config));
    let layers = Arc::new(StdMutex::new(layers));
    let host = SessionHost::new(HostSetup {
        config: Arc::clone(&config),
        layers: Arc::clone(&layers),
        catalog: Arc::clone(&catalog),
        defaults,
        restore,
        persistence: persistence.clone(),
        auth: auth.clone(),
        working_directory: std::env::current_dir().unwrap_or_default(),
        name,
        idle_grace,
        live_capacity: None,
        list_coalesce: None,
    })?;
    Ok(ComposedHost {
        host,
        config,
        layers,
        catalog,
    })
}
