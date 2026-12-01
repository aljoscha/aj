//! The session host: lifecycle, fan-out, attach, commands, reads.
//!
//! Every test drives the real host over the scripted provider, so the
//! frames asserted on are the ones a network server would serialize and
//! the client fold ([`SessionClient`]) would receive.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant};

use aj_agent::events::{AgentEvent, AgentId, AgentSettings, CompactionPhase};
use aj_agent::tool::{TaskKind, TaskOutputSource, TaskRead, TaskStatus};
use aj_app::chat::ChatState;
use aj_app::client::SessionClient;
use aj_app::host::{
    AttachRequest, Attachment, Command, CommandOutcome, CreateError, HeadTarget, HostError,
    HostSetup, LOCK_PROBE_TICK, QueueOp, SessionHost, SettingsAxis, SettingsChange,
};
use aj_app::session_setup::{RunConfigDefaults, RunConfigSnapshot};
use aj_app::settings::{ConfigLayers, PersistAction};
use aj_app::test_support::{
    CanonicalState, RecordedTasks, assert_canonical_eq, assert_no_dangling, finalized_text_message,
    finalized_text_message_with_usage, queue_follow_up, queued_counts, queued_kind,
    queued_messages, queued_text, scripted_model_info, stored_messages, waiting_notices,
};
use aj_conf::{Config, ConfigLayer, ConfigThinkingDisplay};
use aj_models::auth::AuthStorage;
use aj_models::scripted::{ExhaustedBehavior, ScriptedProvider};
use aj_models::types::{
    AssistantContent, AssistantError, AssistantMessage, ErrorCategory, StopReason, ToolCall,
    UserContent,
};
use aj_session::{ProjectSessions, SessionLock, SessionLog, fail_sqlite_commits};
use aj_wire::{Frame, ModelSelection, SessionSettings, SessionSummary};
use tempfile::TempDir;
use tracing_subscriber::fmt::MakeWriter;

#[cfg(target_os = "linux")]
#[path = "session_host/cell_delegation.rs"]
mod cell_delegation;
#[cfg(target_os = "linux")]
#[path = "session_host/delegation_cancel.rs"]
mod delegation_cancel;
#[cfg(target_os = "linux")]
#[path = "session_host/foreground.rs"]
mod foreground;
#[path = "session_host/goals.rs"]
mod goals;
#[path = "session_host/interruptions.rs"]
mod interruptions;
#[path = "session_host/prompts.rs"]
mod prompts;
#[cfg(target_os = "linux")]
#[path = "session_host/reads.rs"]
mod reads;
#[path = "session_host/recovery.rs"]
mod recovery;
#[cfg(target_os = "linux")]
#[path = "session_host/stopped.rs"]
mod stopped;
#[path = "session_host/storage.rs"]
mod storage;
#[path = "session_host/sub_agents.rs"]
mod sub_agents;
#[cfg(target_os = "linux")]
#[path = "session_host/tasks.rs"]
mod tasks;

/// Every wait in this file is bounded by this, so a wedged host fails a
/// test instead of hanging CI.
const DEADLINE: Duration = Duration::from_secs(20);

/// Long enough for the host's `list` debounce to publish whatever it had
/// coalesced, so a test can tell "nothing more is coming" from "not yet".
const LIST_SETTLE: Duration = Duration::from_millis(600);

/// The `list` coalescing window every host in this file is built with.
///
/// Shorter than the production default so that waiting out a window stays
/// cheap. Also used to turn a measured burst duration into how many frames
/// that burst is allowed to produce.
const LIST_WINDOW: Duration = Duration::from_millis(200);

#[derive(Clone)]
struct TraceCapture(Arc<StdMutex<Vec<u8>>>);

struct TraceWriter(Arc<StdMutex<Vec<u8>>>);

impl Write for TraceWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .expect("trace capture mutex poisoned")
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for TraceCapture {
    type Writer = TraceWriter;

    fn make_writer(&'a self) -> Self::Writer {
        TraceWriter(Arc::clone(&self.0))
    }
}

fn trace_capture() -> (Arc<StdMutex<Vec<u8>>>, usize) {
    static CAPTURE: OnceLock<Arc<StdMutex<Vec<u8>>>> = OnceLock::new();
    let capture = Arc::clone(CAPTURE.get_or_init(|| {
        let capture = Arc::new(StdMutex::new(Vec::new()));
        tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_target(false)
            .with_writer(TraceCapture(Arc::clone(&capture)))
            .try_init()
            .expect("install the session-host test trace capture");
        capture
    }));
    let start = capture.lock().expect("trace capture mutex poisoned").len();
    (capture, start)
}

fn traces_since(capture: &Arc<StdMutex<Vec<u8>>>, start: usize) -> String {
    let captured = capture.lock().expect("trace capture mutex poisoned");
    String::from_utf8_lossy(&captured[start..]).into_owned()
}

/// A host over a temp sessions store, plus the store handles a test needs
/// to look behind the host's back (the lock, the on-disk log).
struct Harness {
    /// Declared first, so it runs while the store is still there.
    _tasks: RecordedTasks,
    _dir: TempDir,
    persistence: ProjectSessions,
    /// The effective config the host's sessions read, so a test can tune
    /// what a turn does (the compaction budget, say).
    config: Arc<StdMutex<Config>>,
    host: SessionHost,
}

/// Kill the process group a recorded background command leads.
fn kill_task_group(pid: u32) {
    let pid = nix::unistd::Pid::from_raw(i32::try_from(pid).expect("a pid"));
    let _ = nix::sys::signal::killpg(pid, nix::sys::signal::Signal::SIGKILL);
}

/// Whether process `pid` is running, which a process that has exited and
/// is not reaped yet is not.
fn process_running(pid: u32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    !stat
        .rsplit_once(')')
        .is_some_and(|(_, rest)| rest.trim_start().starts_with('Z'))
}

/// The config every harness session reads, with bash's spill files aimed
/// inside `dir`.
///
/// A background task's spill is persisted by contract, so left at the ambient
/// temp directory it would outlive the test that started the task.
fn harness_config(dir: &TempDir) -> Config {
    Config {
        spill_dir: Some(dir.path().join("spill").to_string_lossy().into_owned()),
        ..Config::default()
    }
}

/// How many task notifications the store of `session` holds waiting for
/// `agent` on `harness`'s host, which opens the session if it has not.
async fn notices_waiting(harness: &Harness, session: &str, agent: AgentId) -> usize {
    let handles = harness.host.local_handles(session).await;
    waiting_notices(&handles.expect("live session").journal, agent)
}

impl Harness {
    /// A host whose sessions run the scripted provider replaying
    /// `messages`. Every session materialized from this host shares that
    /// one script, so a test with two concurrent sessions installs a
    /// per-session provider instead (see [`Harness::install_script`]).
    fn new(messages: Vec<AssistantMessage>) -> Self {
        Self::with_provider(scripted(messages, 0, Duration::ZERO))
    }

    /// A host that releases an idle, unattached session after `grace`, for the
    /// tests about what it holds and for how long.
    fn with_idle_grace(messages: Vec<AssistantMessage>, grace: Duration) -> Self {
        Self::with_run_config(
            snapshot(scripted(messages, 0, Duration::ZERO)),
            Vec::new(),
            Some(grace),
            None,
        )
    }

    /// A host whose clients are evicted after `capacity` undeliverable
    /// frames, so a test can watch the eviction-over-buffering rule without
    /// generating hundreds of them.
    fn with_live_capacity(messages: Vec<AssistantMessage>, capacity: usize) -> Self {
        Self::with_run_config(
            snapshot(scripted(messages, 0, Duration::ZERO)),
            Vec::new(),
            None,
            NonZeroUsize::new(capacity),
        )
    }

    fn with_provider(provider: Arc<ScriptedProvider>) -> Self {
        Self::with_catalog(provider, Vec::new())
    }

    fn with_catalog(
        provider: Arc<ScriptedProvider>,
        catalog: Vec<aj_models::registry::ModelInfo>,
    ) -> Self {
        Self::with_run_config(snapshot(provider), catalog, None, None)
    }

    /// A host whose base run config is `run_config`, for tests about what the
    /// host defaults a session to.
    fn with_run_config(
        run_config: RunConfigSnapshot,
        catalog: Vec<aj_models::registry::ModelInfo>,
        idle_grace: Option<Duration>,
        live_capacity: Option<NonZeroUsize>,
    ) -> Self {
        let dir = TempDir::new().expect("tempdir");
        let persistence = ProjectSessions::new(dir.path().join("sessions"));
        let config = Arc::new(StdMutex::new(harness_config(&dir)));
        let host = SessionHost::new(HostSetup {
            config: Arc::clone(&config),
            layers: Arc::new(StdMutex::new(ConfigLayers {
                user: Config::default(),
                project: ConfigLayer::default(),
                project_path: None,
                writes: Default::default(),
            })),
            catalog: Arc::new(catalog),
            defaults: RunConfigDefaults::fixed(run_config),
            restore: None,
            persistence: persistence.clone(),
            auth: AuthStorage::for_test(dir.path().join("auth.json")),
            working_directory: dir.path().to_path_buf(),
            name: None,
            idle_grace,
            live_capacity,
            list_coalesce: Some(LIST_WINDOW),
        })
        .expect("host");
        Self {
            _tasks: RecordedTasks(persistence.clone()),
            _dir: dir,
            persistence,
            config,
            host,
        }
    }

    /// Point one live session at its own script, so sessions on one host
    /// can run turns that do not consume each other's messages. Goes
    /// through the in-process handles, which is also the assertion that
    /// the run config is per session.
    async fn install_script(&self, session: &str, messages: Vec<AssistantMessage>) {
        let handles = self
            .host
            .local_handles(session)
            .await
            .expect("live session");
        let mut cfg = handles
            .run_config
            .lock()
            .expect("run config mutex poisoned");
        cfg.main.provider = scripted(messages, 0, Duration::ZERO);
    }

    /// Leave `session` to this harness's store as a legacy JSONL file with
    /// its sidecars, not imported: what a host from before the database left
    /// behind. Hosts revived afterwards see that store. Returns the file.
    fn demote_to_jsonl(&mut self, session: &str) -> std::path::PathBuf {
        let legacy = self._dir.path().join("legacy-sessions");
        let file = self
            .persistence
            .export_jsonl(session, &legacy)
            .expect("write the session as JSONL");
        self.persistence = ProjectSessions::new(legacy);
        file
    }

    /// The session's stored entries.
    fn stored(&self, session: &str) -> serde_json::Value {
        let records = self.persistence.read_entries(session);
        serde_json::to_value(records.expect("read the stored session")).expect("records serialize")
    }

    /// A second host over the same session store, as a restart or a rival
    /// process would see it.
    fn revive(&self, messages: Vec<AssistantMessage>) -> Harness {
        self.revive_with_idle_grace(messages, None)
    }

    /// A second host over the same store, releasing idle sessions after
    /// `idle_grace`.
    fn revive_with_idle_grace(
        &self,
        messages: Vec<AssistantMessage>,
        idle_grace: Option<Duration>,
    ) -> Harness {
        self.revive_with_timing(messages, idle_grace, LIST_WINDOW)
    }

    fn revive_with_timing(
        &self,
        messages: Vec<AssistantMessage>,
        idle_grace: Option<Duration>,
        list_coalesce: Duration,
    ) -> Harness {
        let run = snapshot(scripted(messages, 0, Duration::ZERO));
        self.revive_with_run_config(run, idle_grace, list_coalesce)
    }

    /// A second host over the same store whose base run config is `run`.
    fn revive_with_run_config(
        &self,
        run: RunConfigSnapshot,
        idle_grace: Option<Duration>,
        list_coalesce: Duration,
    ) -> Harness {
        let dir = TempDir::new().expect("tempdir");
        let config = Arc::new(StdMutex::new(harness_config(&dir)));
        let host = SessionHost::new(HostSetup {
            config: Arc::clone(&config),
            layers: Arc::new(StdMutex::new(ConfigLayers {
                user: Config::default(),
                project: ConfigLayer::default(),
                project_path: None,
                writes: Default::default(),
            })),
            catalog: Arc::new(Vec::new()),
            defaults: RunConfigDefaults::fixed(run),
            restore: None,
            persistence: self.persistence.clone(),
            auth: AuthStorage::for_test(dir.path().join("auth.json")),
            working_directory: dir.path().to_path_buf(),
            name: None,
            idle_grace,
            live_capacity: None,
            list_coalesce: Some(list_coalesce),
        })
        .expect("host");
        Harness {
            _tasks: RecordedTasks(self.persistence.clone()),
            _dir: dir,
            persistence: self.persistence.clone(),
            config,
            host,
        }
    }

    async fn create(&self) -> String {
        self.host.create().await.expect("create session")
    }

    async fn prompt(&self, session: &str, text: &str) {
        self.host
            .command(session, prompt(text))
            .await
            .expect("prompt accepted");
    }
}

/// User persistence resolves HOME, so only the child gets an isolated home.
/// A current-thread runtime makes blocking a host caller observable even when
/// the machine has spare worker threads.
#[test]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: 250ms blocked config-write observation window"
)]
fn concurrent_config_edits_preserve_disables_and_keep_readers_available() {
    const CHILD: &str = "AJ_CONFIG_EDITS_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let home = TempDir::new().unwrap();
        let thread = std::thread::current();
        let test = thread.name().expect("libtest names the test thread");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture", "--format=pretty"])
            .env(CHILD, "1")
            .env("HOME", home.path())
            .env_remove("AJ_HOME")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success()
                && stdout.contains("test result: ok. 1 passed; 0 failed; 0 ignored;"),
            "child failed:\n{}\n{}",
            stdout,
            String::from_utf8_lossy(&output.stderr),
        );
        return;
    }
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let harness = Harness::new(Vec::new());
            let session = harness.create().await;
            let names: Vec<_> = (0..12)
                .map(|i| format!("concurrent-skill-{i:02}"))
                .collect();
            for name in &names {
                let dir = harness._dir.path().join(".aj/skills").join(name);
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(
                    dir.join("SKILL.md"),
                    format!("---\nname: {name}\ndescription: test skill\n---\nTest skill.\n"),
                )
                .unwrap();
            }
            let initial = harness.host.config(&session).await.unwrap();
            assert_eq!(initial.skills.len(), names.len());
            let path = Config::config_file_path().unwrap();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "# config edits fixture\n").unwrap();
            let lock_path = path.with_extension("toml.lock");
            std::fs::create_dir(&lock_path).unwrap();

            let mut writes = tokio::task::JoinSet::new();
            for name in &names {
                let host = harness.host.clone();
                let session = session.clone();
                let name = name.clone();
                writes.spawn(async move {
                    host.toggle_skill(
                        &session,
                        aj_wire::SkillToggle {
                            name,
                            disable: true,
                        },
                    )
                    .await
                });
            }
            let host = harness.host.clone();
            let edit_session = session.clone();
            writes.spawn(async move {
                host.edit_config(
                    &edit_session,
                    aj_wire::ConfigEdit {
                        key: "auto_compact".into(),
                        value: Some("false".into()),
                        persist: PersistAction::User,
                    },
                )
                .await
            });

            // Keep persistence behind the disk lock while the callers contend.
            // Neither a completed write nor a stalled runtime is acceptable.
            let start = Instant::now();
            let completion =
                tokio::time::timeout(Duration::from_millis(250), writes.join_next()).await;
            let snapshot = bounded(
                "config readers during persistence",
                harness.host.config(&session),
            )
            .await;
            let responsive = start.elapsed() < Duration::from_secs(2);
            let disk_before_release = Config::load();
            std::fs::remove_dir(&lock_path).unwrap();
            assert!(
                responsive,
                "config persistence blocked the runtime or snapshot reader"
            );
            assert!(
                completion.is_err(),
                "a write completed while its disk lock was held"
            );
            assert_eq!(
                serde_json::to_value(snapshot.unwrap()).unwrap(),
                serde_json::to_value(initial).unwrap(),
                "unpersisted edits became visible"
            );
            assert!(disk_before_release.1.is_empty());
            assert!(disk_before_release.0.disabled_skills.is_empty());
            bounded("all config edits", async {
                while let Some(result) = writes.join_next().await {
                    result.unwrap().unwrap();
                }
            })
            .await;

            let (disk, diagnostics) = Config::load();
            assert!(diagnostics.is_empty(), "{diagnostics:?}");
            let mut disabled = disk.disabled_skills.clone();
            disabled.sort();
            assert_eq!(disabled, names, "a concurrent skill disable was lost");
            let snapshot = harness.host.config(&session).await.unwrap();
            let disk_values = aj_app::settings::host_values(&disk);
            assert_eq!(snapshot.user, disk_values);
            assert_eq!(snapshot.effective, disk_values);
            assert_eq!(
                aj_app::settings::host_values(&harness.config.lock().unwrap()),
                disk_values
            );
            assert_eq!(snapshot.user["auto_compact"], "false");

            let saved = std::fs::read_to_string(&path).unwrap();
            std::fs::write(&path, "[invalid TOML").unwrap();
            let enable = aj_wire::SkillToggle {
                name: names[0].clone(),
                disable: false,
            };
            assert!(matches!(
                harness.host.toggle_skill(&session, enable.clone()).await,
                Err(HostError::Internal(_))
            ));
            assert_eq!(
                serde_json::to_value(harness.host.config(&session).await.unwrap()).unwrap(),
                serde_json::to_value(snapshot).unwrap()
            );
            assert_eq!(
                aj_app::settings::host_values(&harness.config.lock().unwrap()),
                disk_values
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "[invalid TOML");
            std::fs::write(&path, saved).unwrap();
            harness.host.toggle_skill(&session, enable).await.unwrap();
            let (disk, diagnostics) = Config::load();
            assert!(diagnostics.is_empty());
            disabled = disk.disabled_skills.clone();
            disabled.sort();
            assert_eq!(disabled, names[1..]);
            let snapshot = harness.host.config(&session).await.unwrap();
            assert_eq!(snapshot.user, aj_app::settings::host_values(&disk));
            assert_eq!(snapshot.effective, snapshot.user);
            assert_eq!(
                aj_app::settings::host_values(&harness.config.lock().unwrap()),
                snapshot.user
            );
            harness.host.shutdown().await;
        });
}

/// Explicit model saves pin both keys without turning catalog metadata or
/// unrelated built-in defaults into user overrides.
#[test]
fn user_model_saves_pin_both_keys_and_publish_only_after_success() {
    const CHILD: &str = "AJ_MODEL_SAVES_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let home = TempDir::new().unwrap();
        let thread = std::thread::current();
        let test = thread.name().expect("libtest names the test thread");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture", "--format=pretty"])
            .env(CHILD, "1")
            .env("HOME", home.path())
            .env_remove("AJ_HOME")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success()
                && stdout.contains("test result: ok. 1 passed; 0 failed; 0 ignored;"),
            "child failed:\n{}\n{}",
            stdout,
            String::from_utf8_lossy(&output.stderr),
        );
        return;
    }
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            const UNRELATED: &str = "# keep my settings\nauto_compact = false # deliberate\n";
            let path = Config::config_file_path().unwrap();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            for (key, api_key, name_key, name) in [
                ("model", "model_api", "model_name", "claude-opus-5"),
                (
                    "oracle_model",
                    "oracle_model_api",
                    "oracle_model_name",
                    "claude-fable-5-2",
                ),
            ] {
                let mut selected = scripted_model_info();
                selected.provider = "anthropic".into();
                selected.id = name.into();
                selected.base_url = "https://catalog.example/v1".into();
                let alternate = scripted_model_info();
                let alternate_value = format!("{}/{}", alternate.provider, alternate.id);
                let harness = Harness::with_catalog(
                    scripted(Vec::new(), 0, Duration::ZERO),
                    vec![selected, alternate],
                );
                let session = harness.create().await;
                let edit = aj_wire::ConfigEdit {
                    key: key.into(),
                    value: Some(format!("anthropic/{name}")),
                    persist: PersistAction::User,
                };
                let api_line = format!("{api_key} = \"anthropic\"");
                let name_line = format!("{name_key} = \"{name}\"");
                let assert_saved = || {
                    let raw = std::fs::read_to_string(&path).unwrap();
                    assert!(raw.contains(UNRELATED), "{key}: {raw}");
                    let (written, diagnostics) = Config::load_layer();
                    assert!(diagnostics.is_empty(), "{diagnostics:?}");
                    let mut expected = vec!["auto_compact", api_key, name_key];
                    expected.sort_unstable();
                    assert_eq!(
                        written.set_keys().collect::<Vec<_>>(),
                        expected,
                        "{key}: only the selected pair may be added"
                    );
                    let values =
                        aj_app::settings::host_values(&written.overlay_onto(&Config::default()));
                    assert_eq!(values[api_key], "anthropic");
                    assert_eq!(values[name_key], name);
                };

                // The in-memory pair already equals the built-in selection.
                // Each disk fixture must still acquire both explicit keys.
                for partial in [String::new(), api_line.clone(), name_line.clone()] {
                    let before = harness.host.config(&session).await.unwrap();
                    assert_eq!(before.user[api_key], "anthropic");
                    assert_eq!(before.user[name_key], name);
                    assert_eq!(before.effective[api_key], "anthropic");
                    assert_eq!(before.effective[name_key], name);
                    std::fs::write(&path, format!("{UNRELATED}{partial}\n")).unwrap();
                    harness
                        .host
                        .edit_config(&session, edit.clone())
                        .await
                        .unwrap();
                    assert_saved();
                }

                harness
                    .host
                    .edit_config(
                        &session,
                        aj_wire::ConfigEdit {
                            value: Some(alternate_value),
                            ..edit.clone()
                        },
                    )
                    .await
                    .unwrap();
                let before = harness.host.config(&session).await.unwrap();
                assert_ne!(before.user[api_key], "anthropic");
                assert_ne!(before.user[name_key], name);
                let effective_before =
                    aj_app::settings::schema_values(&harness.config.lock().unwrap());
                let saved = std::fs::read_to_string(&path).unwrap();
                std::fs::write(&path, "[invalid TOML").unwrap();
                assert!(matches!(
                    harness.host.edit_config(&session, edit.clone()).await,
                    Err(HostError::Internal(_))
                ));
                assert_eq!(
                    serde_json::to_value(harness.host.config(&session).await.unwrap()).unwrap(),
                    serde_json::to_value(before).unwrap(),
                    "{key}: a failed save must not publish a config snapshot"
                );
                assert_eq!(
                    aj_app::settings::schema_values(&harness.config.lock().unwrap()),
                    effective_before,
                    "{key}: a failed save must not change effective config"
                );
                assert_eq!(std::fs::read_to_string(&path).unwrap(), "[invalid TOML");
                std::fs::write(&path, saved).unwrap();
                harness.host.edit_config(&session, edit).await.unwrap();
                assert_saved();
                let after = harness.host.config(&session).await.unwrap();
                assert_eq!(after.user[api_key], "anthropic");
                assert_eq!(after.user[name_key], name);
                assert_eq!(after.effective, after.user);
                assert_eq!(
                    aj_app::settings::host_values(&harness.config.lock().unwrap()),
                    after.user
                );
                harness.host.shutdown().await;
            }
        });
}

fn scripted(
    messages: Vec<AssistantMessage>,
    chunk_size: usize,
    chunk_delay: Duration,
) -> Arc<ScriptedProvider> {
    Arc::new(
        ScriptedProvider::from_messages(messages, chunk_size, chunk_delay)
            .on_exhausted(ExhaustedBehavior::Panic),
    )
}

fn snapshot(provider: Arc<ScriptedProvider>) -> RunConfigSnapshot {
    {
        let main = aj_app::session_setup::ModelConfig {
            provider,
            model_info: Arc::new(scripted_model_info()),
            stream_options: aj_models::types::StreamOptions::default(),
            thinking: None,
            thinking_display: None,
            speed: None,
            model_key: ("scripted".to_string(), "scripted".to_string()),
        };
        RunConfigSnapshot {
            oracle: main.clone(),
            main,
            accounts: Default::default(),
            session_id: None,
            tasks_dir: None,
        }
    }
}

struct FixedTaskOutput;

impl TaskOutputSource for FixedTaskOutput {
    fn snapshot(&self) -> TaskRead {
        TaskRead {
            stdout_tail: "stdout tail".into(),
            stderr_tail: "stderr tail".into(),
            stdout_total_bytes: 50,
            stderr_total_bytes: 12,
            spill_path: Some("/host/private/spill".into()),
            report: Some("agent report".into()),
        }
    }
}

fn prompt(text: &str) -> Command {
    Command::Prompt {
        agent: AgentId::Main,
        content: vec![UserContent::text(text)],
    }
}

/// A message that calls `tool` and stops for its result.
fn calling(text: &str, call_id: &str, tool: &str, args: serde_json::Value) -> AssistantMessage {
    let mut message = finalized_text_message(text);
    message.content.push(AssistantContent::ToolCall(ToolCall {
        is_raw: false,
        id: call_id.to_string(),
        name: tool.to_string(),
        arguments: args,
    }));
    message.stop_reason = StopReason::ToolUse;
    message
}

fn env_bash_turn(call_id: &str) -> Vec<AssistantMessage> {
    vec![
        calling(
            "checking session identity",
            call_id,
            "bash",
            serde_json::json!({
                "command": "printf 'actor=%s case=%s/%s fixed=%s' \"$BEADS_ACTOR\" \"$AJ_CASE\" \"$aj_case\" \"$AGENT\"",
                "description": "read session environment"
            }),
        ),
        finalized_text_message("identity checked"),
    ]
}

/// A turn that spawns a blocking sub-agent, then concludes. The parent and
/// the child share the provider, so the scripts are consumed in run order.
fn sub_agent_turn() -> Vec<AssistantMessage> {
    vec![
        calling(
            "delegating that",
            "call-sub",
            "agent",
            serde_json::json!({"task": "look into it"}),
        ),
        finalized_text_message("the sub found nothing"),
        finalized_text_message("nothing to report"),
    ]
}

/// A turn that spawns a background sub-agent and keeps working, so the
/// child's appends interleave with the parent's.
fn background_sub_turn() -> Vec<AssistantMessage> {
    vec![
        calling(
            "kicking that off",
            "call-bg",
            "agent",
            serde_json::json!({"task": "look into it", "run_in_background": true}),
        ),
        finalized_text_message(PARENT_ANSWER),
        finalized_text_message("the background sub is done"),
        // The background task's task notification wakes the parent, which
        // runs one more inference to acknowledge it.
        finalized_text_message("noted, thanks"),
    ]
}

/// Await `future`, failing the test rather than hanging.
async fn bounded<T>(what: &str, future: impl std::future::Future<Output = T>) -> T {
    match tokio::time::timeout(DEADLINE, future).await {
        Ok(value) => value,
        Err(_) => panic!("timed out waiting for {what}"),
    }
}

/// One session to attach, with no cursor.
fn attach_request(session: &str) -> AttachRequest {
    AttachRequest {
        session: session.to_string(),
        cursor: None,
    }
}

/// Collect frames until `done` accepts one, that frame included.
async fn frames_until(
    stream: &mut Attachment,
    what: &str,
    mut done: impl FnMut(&Frame) -> bool,
) -> Vec<Frame> {
    let mut out = Vec::new();
    bounded(what, async {
        while let Some(frame) = stream.recv().await {
            let stop = done(&frame);
            out.push(frame);
            if stop {
                return;
            }
        }
        panic!("the stream closed before {what}");
    })
    .await;
    out
}

/// Whether `frame` is the `state` frame reporting the main agent idle.
fn idle_state(frame: &Frame) -> bool {
    matches!(frame, Frame::State { working: false, .. })
}

/// Frames up to and including the `state` frame that reports the session
/// idle again. A command that starts a turn publishes `working: true`
/// before it returns, so the next idle `state` is that turn's end.
async fn until_idle(stream: &mut Attachment) -> Vec<Frame> {
    frames_until(stream, "the turn to settle", idle_state).await
}

/// The `(steering, follow_up)` counts a `QueueUpdate` frame carries, or
/// `None` for any other frame.
fn queue_counts(frame: &Frame) -> Option<(usize, usize)> {
    let Frame::Event { event, .. } = frame else {
        return None;
    };
    match event.known()? {
        AgentEvent::QueueUpdate {
            steering,
            follow_up,
            ..
        } => Some((steering.len(), follow_up.len())),
        _ => None,
    }
}

/// Drain frames until the session reports itself idle with no live
/// background task, so a run whose background sub-agent outlives the
/// parent turn is fully covered.
async fn settle(harness: &Harness, session: &str, stream: &mut Attachment) -> Vec<Frame> {
    let mut out = Vec::new();
    bounded("the session to go quiet", async {
        loop {
            out.extend(drained(stream));
            let list = harness.host.sessions().await.expect("sessions");
            let quiet = list
                .sessions
                .iter()
                .find(|entry| entry.id == session)
                .is_some_and(|entry| !entry.working)
                && running_tasks(&harness.host, session).await == 0;
            if quiet {
                out.extend(drained(stream));
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    out
}

/// Everything already queued on the stream, without waiting.
fn drained(stream: &mut Attachment) -> Vec<Frame> {
    let mut out = Vec::new();
    while let Some(frame) = stream.try_recv() {
        out.push(frame);
    }
    out
}

/// The frames of one session. A stream carries every session's durable and
/// reliable-transient frames, attached or not, so a test that
/// asserts on one session has to say which.
fn only(frames: Vec<Frame>, session: &str) -> Vec<Frame> {
    frames
        .into_iter()
        .filter(|frame| frame.session() == Some(session))
        .collect()
}

/// The events `frames` announce, in order.
fn events(frames: &[Frame]) -> Vec<AgentEvent> {
    let events = frames.iter().filter_map(|frame| match frame {
        Frame::Event { event, .. } => event.known().cloned(),
        _ => None,
    });
    events.collect()
}

/// The messages `frame` commits, each with its agent.
fn stored(frame: &Frame) -> Vec<(AgentId, aj_agent::message::AgentMessage)> {
    stored_messages(std::slice::from_ref(frame))
}

/// Whether `frames` announce a notice reading exactly `text`.
fn notice(frames: &[Frame], text: &str) -> bool {
    events(frames).iter().any(
        |event| matches!(event, AgentEvent::Notice { text: announced, .. } if announced == text),
    )
}

/// The text of every `Error` event in `frames`.
fn errors(frames: &[Frame]) -> Vec<String> {
    events(frames)
        .iter()
        .filter_map(|event| match event {
            AgentEvent::Error { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

/// The notice the host publishes for a turn that was cancelled. A turn that
/// ran to completion publishes none, which is what makes it evidence.
const CANCELLED: &str = "Turn cancelled.";

/// One event's `type` tag, for assertion messages that name a sequence of
/// events without dumping their payloads.
fn event_kind(event: &AgentEvent) -> String {
    serde_json::to_value(event)
        .ok()
        .and_then(|value| value["type"].as_str().map(str::to_string))
        .unwrap_or_default()
}

/// The `(seq, entry_id)` of every entry `frames` carry that is a message,
/// the start or the end of a sub-agent's run, or a compaction's record,
/// in delivery order.
fn durable(frames: &[Frame]) -> Vec<(u64, String)> {
    use aj_session::LogEntryKind as Kind;
    let entries = placed(frames).into_iter().filter(|placed| {
        matches!(
            placed.entry.entry,
            Kind::Message { .. }
                | Kind::SubAgentSpawn { .. }
                | Kind::SubAgentEnd { .. }
                | Kind::Compaction { .. }
                | Kind::CompactionFailed { .. }
                | Kind::Context { .. }
        )
    });
    entries
        .map(|placed| (placed.seq, placed.entry.id.clone()))
        .collect()
}

/// Every entry `frames` carry, in delivery order, as a client reads them.
fn placed(frames: &[Frame]) -> Vec<aj_session::PlacedEntry> {
    frames
        .iter()
        .filter_map(|frame| match frame {
            Frame::Entries { entries, .. } => {
                Some(aj_app::test_support::entries_of(entries).entries)
            }
            _ => None,
        })
        .flatten()
        .collect()
}

/// An entry with its position and thread, in a form that compares.
fn placed_json(placed: &aj_session::PlacedEntry) -> serde_json::Value {
    serde_json::json!({
        "seq": placed.seq,
        "thread": placed.thread,
        "entry": *placed.entry,
    })
}

/// The position and id of the first assistant message `frames` carry.
fn assistant_entry(frames: &[Frame]) -> Option<(u64, String)> {
    placed(frames).into_iter().find_map(|placed| {
        let aj_session::LogEntryKind::Message { message } = &placed.entry.entry else {
            return None;
        };
        matches!(
            message.as_stored_wire(),
            Some(aj_models::types::Message::Assistant(_))
        )
        .then(|| (placed.seq, placed.entry.id.clone()))
    })
}

/// The concatenated assistant text of every stored response.
fn assistant_text(frames: &[Frame]) -> String {
    let messages = stored_messages(frames);
    let responses = messages
        .iter()
        .filter_map(|(_, message)| match message.as_stored_wire() {
            Some(aj_models::types::Message::Assistant(assistant)) => Some(assistant),
            _ => None,
        });
    responses
        .flat_map(|assistant| {
            assistant
                .content
                .iter()
                .filter_map(|block| match block {
                    AssistantContent::Text(text) => Some(text.text.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>()
        .join("|")
}

fn epoch_of(frames: &[Frame]) -> String {
    frames
        .iter()
        .find_map(|frame| match frame {
            Frame::State { epoch, .. } => Some(epoch.clone()),
            _ => None,
        })
        .expect("a state frame carries the epoch")
}

/// One attached client: the real fold plus the chat model it folds into.
struct Client {
    client: SessionClient,
    chat: ChatState,
    stream: Attachment,
    /// Every frame applied so far, in order.
    applied: Vec<Frame>,
}

impl Client {
    /// Attach `session` with no cursor and apply the whole attach block.
    async fn attach(host: &SessionHost, session: &str) -> Self {
        let stream = host
            .attach(&[AttachRequest {
                session: session.to_string(),
                cursor: None,
            }])
            .await
            .expect("attach");
        let mut this = Self {
            client: SessionClient::new(session.to_string()),
            chat: ChatState::new(aj_agent::events::AgentSettings {
                context_window: 200_000,
                ..settings()
            }),
            stream,
            applied: Vec::new(),
        };
        this.apply_block().await;
        this
    }

    /// Apply frames up to and including the block's `caught_up`, returning
    /// them so a test can assert on what the block carried.
    async fn apply_block(&mut self) -> Vec<Frame> {
        let frames = frames_until(&mut self.stream, "caught_up", |frame| {
            matches!(frame, Frame::CaughtUp { .. })
        })
        .await;
        for frame in &frames {
            self.apply(frame.clone());
        }
        frames
    }

    /// Attach again, offering `cursor`, and apply the block that follows.
    ///
    /// The old stream is dropped only once the new one has been served, so
    /// nothing is lost in between: this is a client re-attaching to reconcile
    /// an older cursor, not one recovering from a disconnect.
    async fn reattach(&mut self, host: &SessionHost, cursor: aj_wire::Cursor) -> Vec<Frame> {
        self.stream = host
            .attach(&[AttachRequest {
                session: self.client.session().to_string(),
                cursor: Some(cursor),
            }])
            .await
            .expect("re-attach");
        self.apply_block().await
    }

    /// Fold everything already queued on the stream, without waiting. The
    /// frame a command earns is queued before the command returns, so this
    /// is enough to see its effect.
    fn drain_into_fold(&mut self) -> Vec<Frame> {
        let frames = drained(&mut self.stream);
        for frame in &frames {
            self.apply(frame.clone());
        }
        frames
    }

    /// Fold until the session reports idle, returning what was folded so a
    /// test can assert on the frames as well as on the resulting state.
    async fn pump_until_idle(&mut self) -> Vec<Frame> {
        let frames = until_idle(&mut self.stream).await;
        for frame in &frames {
            self.apply(frame.clone());
        }
        frames
    }

    fn apply(&mut self, frame: Frame) {
        self.applied.push(frame.clone());
        let _ = self.client.apply(&mut self.chat, frame);
    }

    fn canonical(&self) -> CanonicalState {
        CanonicalState::of(&self.chat, &self.client)
    }
}

/// The thinking effort one live session's run config stages.
async fn thinking(host: &SessionHost, session: &str) -> Option<aj_models::ThinkingConfig> {
    let handles = host.local_handles(session).await.expect("live session");
    let cfg = handles
        .run_config
        .lock()
        .expect("run config mutex poisoned");
    cfg.main.thinking.clone()
}

/// The `(status, finished)` of sub-agent `child`'s box in the main
/// transcript.
fn sub_box(state: &CanonicalState, child: usize) -> (aj_app::chat::SubAgentStatus, bool) {
    state
        .agent(AgentId::Main)
        .expect("main transcript")
        .entries
        .iter()
        .find_map(|entry| match entry {
            aj_app::test_support::CanonicalEntry::SubAgent {
                child: n,
                status,
                finished,
                ..
            } if *n == child => Some((*status, *finished)),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no box for sub-agent {child}"))
}

/// The tools the main transcript's cells name, in order.
fn main_tools(state: &CanonicalState) -> Vec<String> {
    state
        .agent(AgentId::Main)
        .expect("main transcript")
        .entries
        .iter()
        .filter_map(|entry| match entry {
            aj_app::test_support::CanonicalEntry::Tool { tool, .. } => Some(tool.clone()),
            _ => None,
        })
        .collect()
}

fn main_tool_content(state: &CanonicalState, call_id: &str) -> serde_json::Value {
    state
        .agent(AgentId::Main)
        .expect("main transcript")
        .entries
        .iter()
        .find_map(|entry| match entry {
            aj_app::test_support::CanonicalEntry::Tool {
                call_id: seen,
                content,
                ..
            } if seen == call_id => Some(content.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no tool result for call {call_id}"))
}

/// The report sub-agent `child`'s box renders, which is what a client shows
/// for a run it is not observing.
fn sub_report(state: &CanonicalState, child: usize) -> Option<String> {
    state
        .agent(AgentId::Main)
        .expect("main transcript")
        .entries
        .iter()
        .find_map(|entry| match entry {
            aj_app::test_support::CanonicalEntry::SubAgent {
                child: n, report, ..
            } if *n == child => Some(report.clone()),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no box for sub-agent {child}"))
}

fn settings() -> AgentSettings {
    AgentSettings {
        context_window: 0,
        provider: "scripted".into(),
        model_id: "scripted".into(),
        thinking: "off".into(),
        thinking_display: "default".into(),
        speed: "default".into(),
        verbosity: "default".into(),
    }
}

/// The text of every assistant row in `agent`'s transcript, streaming rows
/// included.
fn assistant_rows(chat: &ChatState, agent: AgentId) -> Vec<String> {
    rows(chat, agent, |kind| match kind {
        aj_app::chat::EntryKind::Assistant(assistant) => Some(
            assistant
                .message
                .content
                .iter()
                .filter_map(|block| match block {
                    AssistantContent::Text(text) => Some(text.text.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join(""),
        ),
        _ => None,
    })
}

/// The tool every tool cell in `agent`'s transcript names.
fn tool_cells(chat: &ChatState, agent: AgentId) -> Vec<String> {
    rows(chat, agent, |kind| match kind {
        aj_app::chat::EntryKind::Tool(tool) => Some(tool.tool.clone()),
        _ => None,
    })
}

fn rows(
    chat: &ChatState,
    agent: AgentId,
    pick: impl Fn(&aj_app::chat::EntryKind) -> Option<String>,
) -> Vec<String> {
    chat.transcript(agent)
        .map(|transcript| {
            transcript
                .entries()
                .iter()
                .filter_map(|entry| pick(&entry.kind))
                .collect()
        })
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// 1. Creation and materialization
// ---------------------------------------------------------------------------

/// A created session runs a turn, and its frames carry its id, its epoch,
/// and the durable positions of the entries the turn appended.
#[tokio::test]
async fn a_created_session_runs_a_turn_and_publishes_its_frames() {
    let harness = Harness::new(vec![finalized_text_message("hello back")]);
    let session = harness.create().await;
    let mut stream = harness
        .host
        .attach(&[AttachRequest {
            session: session.clone(),
            cursor: None,
        }])
        .await
        .expect("attach");
    let block = frames_until(&mut stream, "caught_up", |frame| {
        matches!(frame, Frame::CaughtUp { .. })
    })
    .await;
    assert!(
        matches!(&block[0], Frame::State { session: s, .. } if *s == session),
        "the block opens with this session's state frame",
    );

    harness.prompt(&session, "hi").await;
    let frames = until_idle(&mut stream).await;

    assert_eq!(assistant_text(&frames), "hello back");
    assert!(
        frames.iter().all(|frame| match frame {
            Frame::Event { session: s, .. }
            | Frame::Entries { session: s, .. }
            | Frame::State { session: s, .. } => *s == session,
            Frame::List { .. } => true,
            other => panic!("unexpected frame kind {other:?}"),
        }),
        "every session-scoped frame names this session",
    );
    let seqs: Vec<u64> = durable(&frames).into_iter().map(|(seq, _)| seq).collect();
    assert!(
        seqs.windows(2).all(|pair| pair[0] < pair[1]),
        "live durable seqs are strictly increasing: {seqs:?}",
    );
    harness.host.shutdown().await;
}

#[tokio::test]
async fn explicit_creation_applies_settings_before_its_first_prompt() {
    let harness = Harness::new(vec![finalized_text_message("created remotely")]);
    let session = harness
        .host
        .create_with(
            Some(SessionSettings {
                account: None,
                model: Some(ModelSelection {
                    api: "scripted".into(),
                    url: None,
                    name: "scripted".into(),
                }),
                thinking: Some("off".into()),
                thinking_display: Some("detailed".into()),
                speed: Some("fast".into()),
                verbosity: Some("high".into()),
                oracle_model: None,
                oracle_thinking: None,
                oracle_verbosity: None,
            }),
            Some(vec![UserContent::text("begin")]),
            None,
            None,
        )
        .await
        .expect("create with settings");

    let handles = harness.host.local_handles(&session).await.expect("handles");
    let settings = handles
        .run_config
        .lock()
        .expect("run config mutex poisoned")
        .settings();
    assert_eq!(settings.thinking_display, "detailed");
    assert_eq!(settings.speed, "fast");
    assert_eq!(settings.verbosity, "high");

    let client = Client::attach(&harness.host, &session).await;
    assert!(
        format!("{:?}", client.canonical()).contains("created remotely"),
        "the optional prompt was accepted after creation",
    );
    harness.host.shutdown().await;
}

#[tokio::test]
async fn a_creation_label_survives_the_first_transcript_publication() {
    let harness = Harness::new(vec![finalized_text_message("recorded")]);
    let session = harness
        .host
        .create_with(None, None, Some("fix-auth".to_string()), None)
        .await
        .expect("create with a label before any prompt");
    assert!(
        harness
            .persistence
            .list_sessions()
            .expect("stored sessions")
            .is_empty(),
        "the fixture must not have published a transcript yet",
    );
    assert_eq!(
        tag_of(&harness.host, &session).await.as_deref(),
        Some("fix-auth")
    );
    assert_eq!(
        harness.persistence.read_tag(&session).expect("read"),
        None,
        "the label waits with the session, which is not stored yet",
    );

    harness.prompt(&session, "hi").await;
    harness.host.shutdown().await;
    let revived = harness.revive(Vec::new());
    let row = summary(&revived.host, &session)
        .await
        .expect("published session");
    assert!(
        !row.live,
        "the label is loaded without materializing the session"
    );
    assert_eq!(row.tag.as_deref(), Some("fix-auth"));
    revived.host.shutdown().await;
}

#[tokio::test]
async fn environment_edits_validate_and_preserve_full_selected_map() {
    let harness = Harness::new(vec![finalized_text_message("ready")]);
    let session = harness.host.create().await.unwrap();
    let handles = harness.host.local_handles(&session).await.unwrap();
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "start").await;
    client.pump_until_idle().await;

    for (key, value) in [("A", Some("secret")), ("B", Some("")), ("A", None)] {
        harness
            .host
            .command(
                &session,
                Command::Env {
                    key: key.into(),
                    value: value.map(str::to_string),
                },
            )
            .await
            .unwrap();
    }
    assert_eq!(
        harness.host.environment(&session).await.unwrap(),
        BTreeMap::from([("B".into(), "".into())])
    );
    let notices = |client: &Client| -> Vec<String> {
        let rows = client.chat.transcript(AgentId::Main).unwrap().entries();
        let notices = rows.iter().filter_map(|row| match &row.kind {
            aj_app::chat::EntryKind::Notice(notice) if notice.entry.is_some() => {
                Some(notice.text.clone())
            }
            _ => None,
        });
        notices.collect()
    };
    let before = notices(&client).len();
    let frames = client.drain_into_fold();
    let derived = notices(&client).split_off(before);
    assert_eq!(derived.len(), 3, "every edit has a notice of its entry");
    // The entries carry the map as the store holds it. A notice names keys
    // only, the one a client derives and the one the host confirms with.
    assert!(
        !format!("{derived:?} {:?}", events(&frames)).contains("secret"),
        "a notice carried a value"
    );
    let replay = Client::attach(&harness.host, &session).await;
    assert!(
        !format!("{:?}", replay.canonical()).contains("secret"),
        "replay leaked a value"
    );
    assert_eq!(client.canonical(), replay.canonical());
    let seq = handles.log.lock().await.last_seq();
    for (key, value) in [("B", Some("")), ("missing", None)] {
        harness
            .host
            .command(
                &session,
                Command::Env {
                    key: key.into(),
                    value: value.map(str::to_string),
                },
            )
            .await
            .unwrap();
    }
    for (key, value) in [("", None), ("A=B", None), ("A", Some("bad\0value"))] {
        assert!(matches!(
            harness
                .host
                .command(
                    &session,
                    Command::Env {
                        key: key.into(),
                        value: value.map(str::to_string),
                    }
                )
                .await,
            Err(HostError::Invalid(_))
        ));
    }
    assert_eq!(handles.log.lock().await.last_seq(), seq);
    assert_eq!(
        harness.host.environment(&session).await.unwrap(),
        BTreeMap::from([("B".into(), "".into())])
    );
    harness.host.shutdown().await;
}

#[tokio::test]
async fn session_env_edits_follow_branches_in_real_bash_and_after_restart() {
    let harness = Harness::new([env_bash_turn("first-env"), env_bash_turn("root-env")].concat());
    let mut env = BTreeMap::from([
        ("BEADS_ACTOR".to_string(), "session-actor".to_string()),
        ("AJ_CASE".to_string(), "upper".to_string()),
        ("aj_case".to_string(), "lower".to_string()),
        ("AGENT".to_string(), "session-value".to_string()),
    ]);
    let session = harness
        .host
        .create_with(None, None, None, Some(env.clone()))
        .await
        .expect("create with session env");
    let handles = harness.host.local_handles(&session).await.expect("handles");
    let root = {
        let log = handles.log.lock().await;
        assert_eq!(log.all().session_env(), Some(&env));
        let all = log.all();
        let entries = all.entries_in_order();
        assert!(matches!(
            entries.first().map(|entry| &entry.entry),
            Some(aj_session::LogEntryKind::SystemPrompt { .. })
        ));
        assert!(matches!(
            entries.get(1).map(|entry| &entry.entry),
            Some(aj_session::LogEntryKind::EnvChange { .. })
        ));
        assert!(matches!(
            entries.get(2).map(|entry| &entry.entry),
            Some(aj_session::LogEntryKind::Context { .. })
        ));
        assert!(matches!(
            entries.get(3).map(|entry| &entry.entry),
            Some(aj_session::LogEntryKind::ModelChange { .. })
        ));
        log.system_prompt_id().cloned().expect("system-prompt root")
    };
    assert!(
        harness
            .persistence
            .session_metadata(&session)
            .unwrap()
            .is_none(),
        "creation seeds published before punctuation"
    );

    harness
        .host
        .command(
            &session,
            Command::Env {
                key: "BEADS_ACTOR".into(),
                value: Some("edited-actor".into()),
            },
        )
        .await
        .expect("edit env");
    env.insert("BEADS_ACTOR".into(), "edited-actor".into());

    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "check identity").await;
    client.pump_until_idle().await;
    let edited_head = handles.log.lock().await.head().cloned().unwrap();
    let first = client.canonical();
    assert!(
        main_tool_content(&first, "first-env")
            .to_string()
            .contains("actor=edited-actor case=upper/lower fixed=aj"),
        "the real Bash child did not observe exact session layering: {first:?}"
    );
    harness
        .host
        .command(
            &session,
            Command::Head {
                changes: Default::default(),
                target: HeadTarget::Entry(root),
            },
        )
        .await
        .expect("root switch");
    assert!(harness.host.environment(&session).await.unwrap().is_empty());
    let mut root_client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "check root").await;
    root_client.pump_until_idle().await;
    let inherited = format!(
        "actor={} case={}/{} fixed=aj",
        std::env::var("BEADS_ACTOR").unwrap_or_default(),
        std::env::var("AJ_CASE").unwrap_or_default(),
        std::env::var("aj_case").unwrap_or_default()
    );
    assert!(
        main_tool_content(&root_client.canonical(), "root-env")
            .to_string()
            .contains(&inherited)
    );
    harness
        .host
        .command(
            &session,
            Command::Head {
                changes: Default::default(),
                target: HeadTarget::Entry(edited_head),
            },
        )
        .await
        .expect("restore edited branch");
    assert_eq!(harness.host.environment(&session).await.unwrap(), env);
    // Resume selects the thread last appended to, not an in-memory
    // head pick: the edit is an entry of the thread switched to.
    harness
        .host
        .command(
            &session,
            Command::Env {
                key: "AJ_CASE".into(),
                value: Some("reselected".into()),
            },
        )
        .await
        .expect("edit on selected branch");
    env.insert("AJ_CASE".into(), "reselected".into());
    drop((root_client, client, handles));
    harness.host.shutdown().await;

    let revived = harness.revive(env_bash_turn("revived-env"));
    let mut client = Client::attach(&revived.host, &session).await;
    revived.prompt(&session, "check after restart").await;
    client.pump_until_idle().await;
    let after_restart = client.canonical();
    assert!(
        main_tool_content(&after_restart, "revived-env")
            .to_string()
            .contains("actor=edited-actor case=reselected/lower fixed=aj"),
        "materialization did not restore log-level session identity: {after_restart:?}"
    );
    let handles = revived
        .host
        .local_handles(&session)
        .await
        .expect("revived handles");
    assert_eq!(handles.log.lock().await.all().session_env(), Some(&env));
    drop((client, handles));
    revived.host.shutdown().await;
}

/// A turn the host was stopped in the middle of can be resumed with one
/// Continue, which adds no user message. A finished turn has nothing to
/// continue.
#[tokio::test]
async fn continue_resumes_an_interrupted_turn_once() {
    let harness = Harness::with_provider(scripted(
        vec![finalized_text_message("an answer the restart cuts short")],
        1,
        Duration::from_millis(30),
    ));
    let session = harness.create().await;
    harness.prompt(&session, "do the thing").await;
    harness.host.shutdown().await;

    let revived = harness.revive(vec![finalized_text_message("the thing is done")]);
    let mut client = Client::attach(&revived.host, &session).await;
    revived
        .host
        .command(&session, Command::Continue)
        .await
        .expect("an interrupted turn continues");
    assert_eq!(
        assistant_text(&client.pump_until_idle().await),
        "the thing is done"
    );
    let prompts = aj_session::workspace_history(&revived.persistence, 10, &|| false);
    assert_eq!(prompts.len(), 1, "continuing adds no user message");
    assert!(matches!(
        revived.host.command(&session, Command::Continue).await,
        Err(HostError::Conflict { .. })
    ));
}

/// A finished task's notification that no turn delivered survives the host. The
/// last turn finished, so Continue delivers it, exactly once.
#[tokio::test]
async fn an_undelivered_task_notice_survives_a_restart_and_continue_delivers_it() {
    let harness = Harness::new(vec![finalized_text_message("started it")]);
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "run it").await;
    client.pump_until_idle().await;
    let handles = harness.host.local_handles(&session).await.unwrap();
    let kind = TaskKind::Bash {
        command: "true".into(),
    };
    let (task, _cancel) = handles.task_registry.register_unowned_for_test(
        AgentId::Main,
        "call-1".into(),
        kind.clone(),
        "true".into(),
        Arc::new(FixedTaskOutput),
    );
    handles
        .task_registry
        .finish(
            task,
            TaskStatus::Exited(Some(0)),
            aj_agent::tool::TaskNotice {
                owner: AgentId::Main,
                task_id: task,
                kind,
                label: "true".into(),
                status: TaskStatus::Exited(Some(0)),
                body: "exit 0".into(),
            },
        )
        .expect("an unrecorded task's end is not refused");
    drop((client, handles));
    harness.host.shutdown().await;

    let revived = harness.revive(vec![finalized_text_message("it exited cleanly")]);
    let mut client = Client::attach(&revived.host, &session).await;
    let handles = revived.host.local_handles(&session).await.unwrap();
    assert!(waiting_notices(&handles.journal, AgentId::Main) > 0);
    revived
        .host
        .command(&session, Command::Continue)
        .await
        .expect("pending work continues");
    assert_eq!(
        assistant_text(&client.pump_until_idle().await),
        "it exited cleanly"
    );
    drop((client, handles));
    revived.host.shutdown().await;

    let again = revived.revive(Vec::new());
    let handles = again.host.local_handles(&session).await.unwrap();
    assert_eq!(waiting_notices(&handles.journal, AgentId::Main), 0);
}

/// A message queued behind a busy agent is saved when it is accepted. It
/// survives the host, waits in the restored queue without starting a turn,
/// and the next turn delivers it exactly once. An agent has one pending
/// message, so the prompt that starts that turn joins it: the two are one
/// message, the restored text first.
#[tokio::test]
async fn queued_input_survives_a_restart_and_is_delivered_once() {
    let harness = Harness::with_provider(scripted(
        vec![finalized_text_message(
            "an answer slow enough to queue behind",
        )],
        1,
        Duration::from_millis(30),
    ));
    let session = harness.create().await;
    harness.prompt(&session, "first").await;
    harness.prompt(&session, "queued").await;
    harness.host.shutdown().await;
    let prompts = |harness: &Harness| {
        let mut texts: Vec<_> = aj_session::workspace_history(&harness.persistence, 10, &|| false)
            .into_iter()
            .map(|entry| entry.text)
            .collect();
        texts.reverse();
        texts
    };
    assert_eq!(prompts(&harness), ["first"], "the turn never reached it");

    let revived = harness.revive(vec![finalized_text_message("second answer")]);
    let mut client = Client::attach(&revived.host, &session).await;
    let handles = revived.host.local_handles(&session).await.unwrap();
    assert_eq!(queued_text(&handles.journal, AgentId::Main), "queued");
    assert_eq!(prompts(&revived), ["first"], "restoring starts no turn");

    revived.prompt(&session, "second").await;
    tokio::time::timeout(Duration::from_secs(10), async {
        while prompts(&revived).len() < 2 {
            client.pump_until_idle().await;
        }
    })
    .await
    .expect("the next turn delivers the restored message with its prompt");
    client.pump_until_idle().await;
    assert_eq!(prompts(&revived), ["first", "queued\nsecond"]);
    drop(handles);
    revived.host.shutdown().await;

    let again = revived.revive(Vec::new());
    let handles = again.host.local_handles(&session).await.unwrap();
    assert!(queued_text(&handles.journal, AgentId::Main).is_empty());
    assert_eq!(prompts(&again), ["first", "queued\nsecond"]);
}

/// A session that a host from before the database left as a JSONL file. The
/// first resume imports it. The file and its sidecars stay byte-identical,
/// later work lands in the database, and the session lists once with its
/// label and archive marker.
#[tokio::test]
async fn a_resumed_jsonl_session_is_imported_and_leaves_its_source_unchanged() {
    let mut harness = Harness::new(vec![finalized_text_message("legacy answer")]);
    let env = BTreeMap::from([("BEADS_ACTOR".to_string(), "legacy-actor".to_string())]);
    let session = harness
        .host
        .create_with(None, None, Some("fix-auth".to_string()), Some(env.clone()))
        .await
        .expect("create legacy session");
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "legacy prompt").await;
    assert_eq!(
        assistant_text(&client.pump_until_idle().await),
        "legacy answer"
    );
    let before = client.canonical();
    let cursor = client.client.cursor().expect("legacy cursor");
    harness.host.shutdown().await;
    let written = SessionLog::resume(&harness.persistence, &session).expect("written log");
    let legacy_entries = serde_json::to_value(written.all().entries_in_order()).unwrap();
    let legacy_head = written.head().cloned();
    let legacy_seq = written.last_seq();
    drop(written);

    let source = harness.demote_to_jsonl(&session);
    let meta = harness.persistence.sessions_dir().join("meta");
    std::fs::write(meta.join(format!("{session}.archived")), "").unwrap();
    let files = [
        source,
        meta.join(format!("{session}.tag")),
        meta.join(format!("{session}.archived")),
    ];
    let bytes = || {
        files
            .clone()
            .map(|file| std::fs::read(file).expect("a source file"))
    };
    let source_bytes = bytes();
    assert!(source_bytes[0].ends_with(b"\n") && !source_bytes[1].is_empty());
    assert!(!harness.persistence.in_database(&session).unwrap());

    let revived = harness.revive(vec![finalized_text_message("SQLite answer")]);
    // Not imported, the session is a row with its id, the file's date and
    // the archive marker. Nothing was read from the file or the label.
    let ids = [session.clone()];
    let row = summary(&revived.host, &session).await.expect("listed");
    assert!(!row.live && row.archived);
    assert_eq!(row.tag, None);
    assert!(
        revived
            .host
            .session_previews_for(&ids)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(!revived.persistence.in_database(&session).unwrap());

    client.reattach(&revived.host, cursor).await;
    assert!(revived.persistence.in_database(&session).unwrap());
    assert_eq!(bytes(), source_bytes);
    let row = summary(&revived.host, &session).await.expect("listed");
    assert!(row.live && row.archived);
    assert_eq!(row.tag.as_deref(), Some("fix-auth"));
    assert_eq!(
        revived.host.session_previews_for(&ids).await.unwrap().len(),
        1
    );
    assert_eq!(client.client.session(), session);
    assert_eq!(client.canonical(), before);
    assert_eq!(revived.host.environment(&session).await.unwrap(), env);
    let handles = revived.host.local_handles(&session).await.unwrap();
    {
        let log = handles.log.lock().await;
        assert_eq!(log.session_id(), session);
        assert_eq!(log.head(), legacy_head.as_ref());
        assert_eq!(log.last_seq(), legacy_seq);
        assert_eq!(
            serde_json::to_value(log.all().entries_in_order()).unwrap(),
            legacy_entries
        );
    }

    revived.prompt(&session, "SQLite prompt").await;
    let appended = client.pump_until_idle().await;
    assert_eq!(assistant_text(&appended), "SQLite answer");
    let positions = durable(&appended);
    assert!(!positions.is_empty());
    assert!(positions.iter().all(|(seq, _)| *seq > legacy_seq));
    {
        let log = handles.log.lock().await;
        let all = log.all();
        let entries = all.entries_in_order();
        let prefix_len = legacy_entries.as_array().unwrap().len();
        assert!(entries.len() > prefix_len);
        assert_eq!(
            serde_json::to_value(&entries[..prefix_len]).unwrap(),
            legacy_entries
        );
        // The new work is in the database.
        assert_eq!(
            revived.stored(&session),
            serde_json::to_value(&entries).unwrap()
        );
    }
    let after = client.canonical();
    let cursor = client.client.cursor().unwrap();
    drop(handles);
    revived.host.shutdown().await;
    assert_eq!(bytes(), source_bytes);

    let restarted = revived.revive(Vec::new());
    client.reattach(&restarted.host, cursor).await;
    assert_eq!(client.client.session(), session);
    assert_eq!(client.canonical(), after);
    let fresh = Client::attach(&restarted.host, &session).await;
    assert_eq!(fresh.canonical(), after);
    assert_eq!(restarted.host.environment(&session).await.unwrap(), env);
    let listed = restarted.host.sessions().await.unwrap().sessions;
    let rows: Vec<_> = listed.iter().filter(|row| row.id == session).collect();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].tag.as_deref(), Some("fix-auth"));
    assert!(rows[0].archived);
    restarted.host.shutdown().await;
    assert_eq!(bytes(), source_bytes);
}

#[tokio::test]
async fn an_unstated_axis_defaults_against_the_model_the_session_runs() {
    // A host whose configured level its own model has no word for, which is
    // ordinary: the level comes from a config file, the model from a catalog.
    let mut base = snapshot(scripted(Vec::new(), 0, Duration::ZERO));
    base.main.thinking = Some(aj_models::ThinkingConfig::XHigh);
    let harness = Harness::with_run_config(base, Vec::new(), None, None);

    // Something is stated, but not thinking, so the host defaults that axis
    // against the model it actually runs.
    let session = harness
        .host
        .create_with(
            Some(SessionSettings {
                speed: Some("fast".into()),
                ..SessionSettings::default()
            }),
            None,
            None,
            None,
        )
        .await
        .expect("an unstated axis is the host's to default");
    assert!(
        thinking(&harness.host, &session).await.is_none(),
        "a level the model cannot serve is not what an unstated axis resolves to",
    );

    // Stated, and therefore strict: no clamping, no substitution.
    let refused = harness
        .host
        .create_with(
            Some(SessionSettings {
                thinking: Some("xhigh".into()),
                ..SessionSettings::default()
            }),
            None,
            None,
            None,
        )
        .await
        .expect_err("a stated level the model cannot serve is refused");
    assert!(
        format!("{refused}").contains("does not support thinking level"),
        "the refusal names what went wrong: {refused}",
    );
    harness.host.shutdown().await;
}

/// Creation is the operation that either happens or does not: everything a
/// create can refuse is checked before a log exists, so a refusal leaves
/// nothing discoverable behind. That is the whole of the promise. A step
/// that fails once the session has been minted is not a refusal, which the
/// next test pins.
#[tokio::test]
async fn refused_creation_leaves_no_discoverable_session() {
    let harness = Harness::new(Vec::new());
    for (settings, prompt, tag) in [
        (
            Some(SessionSettings {
                speed: Some("warp!".into()),
                ..SessionSettings::default()
            }),
            None,
            None,
        ),
        (
            Some(SessionSettings {
                model: Some(ModelSelection {
                    api: "missing".into(),
                    url: None,
                    name: "missing".into(),
                }),
                ..SessionSettings::default()
            }),
            None,
            None,
        ),
        (None, Some(Vec::new()), None),
        // A label the store would not keep, which is refused on the same
        // terms as a setting it cannot serve.
        (None, None, Some("two\nlines".to_string())),
        (None, None, Some("l".repeat(aj_session::MAX_TAG_BYTES + 1))),
    ] {
        let refused = harness
            .host
            .create_with(settings, prompt, tag, None)
            .await
            .expect_err("creation is refused");
        assert!(
            matches!(refused, CreateError::Refused(_)),
            "nothing was minted, so there is no session to name: {refused}",
        );
        assert!(
            harness
                .host
                .sessions()
                .await
                .expect("sessions")
                .sessions
                .is_empty(),
            "validation happens before the log is created",
        );
    }

    let refused = harness
        .host
        .create_with(
            None,
            None,
            None,
            Some(BTreeMap::from([("".to_string(), "value".to_string())])),
        )
        .await
        .expect_err("an invalid session env is refused before mint");
    assert!(matches!(refused, CreateError::Refused(_)), "{refused}");
    assert!(
        harness
            .host
            .sessions()
            .await
            .expect("sessions")
            .sessions
            .is_empty(),
        "invalid session env left a discoverable session"
    );
    harness.host.shutdown().await;
}

/// A label given at creation waits with the session and is stored with its
/// first entry, so a store that refuses label writes has nothing to refuse
/// then. Once the session is stored, a label the store will not take is
/// refused and leaves the row and the store as they were.
#[tokio::test]
async fn a_tag_the_store_will_not_take_leaves_the_label_as_it_was() {
    let harness = Harness::new(vec![finalized_text_message("recorded")]);
    // The database refuses every later label write.
    harness.persistence.refuse_sqlite_annotation_writes();

    let session = harness
        .host
        .create_with(None, None, Some("fix-auth".to_string()), None)
        .await
        .expect("a label that is not written yet cannot be refused");
    assert_eq!(
        tag_of(&harness.host, &session).await.as_deref(),
        Some("fix-auth")
    );
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "hi").await;
    client.pump_until_idle().await;
    let stored = || harness.persistence.read_tag(&session).expect("read");
    assert_eq!(
        stored().as_deref(),
        Some("fix-auth"),
        "the first record stored the label with the session",
    );

    let retag = || Command::Tag {
        tag: Some("renamed".to_string()),
    };
    harness
        .host
        .command(&session, retag())
        .await
        .expect_err("the label write cannot land");
    assert_eq!(
        tag_of(&harness.host, &session).await.as_deref(),
        Some("fix-auth"),
        "a label the store would not take is not published as if it had",
    );
    assert_eq!(stored().as_deref(), Some("fix-auth"));

    harness.persistence.allow_sqlite_annotation_writes();
    harness
        .host
        .command(&session, retag())
        .await
        .expect("the session takes the label once the store does");
    assert_eq!(stored().as_deref(), Some("renamed"));
    assert_eq!(
        tag_of(&harness.host, &session).await.as_deref(),
        Some("renamed")
    );
    harness.host.shutdown().await;
}

#[tokio::test]
async fn creation_resolves_real_models_from_the_host_catalog_with_lazy_auth() {
    let mut real = scripted_model_info();
    real.provider = "openai".into();
    real.api = "openai-responses".into();
    real.id = "gpt-catalog".into();
    real.base_url = "https://catalog.example/v1".into();
    let harness = Harness::with_catalog(scripted(Vec::new(), 0, Duration::ZERO), vec![real]);
    let session = harness
        .host
        .create_with(
            Some(SessionSettings {
                model: Some(ModelSelection {
                    api: "openai".into(),
                    url: Some("https://override.example/v1".into()),
                    name: "gpt-catalog".into(),
                }),
                ..SessionSettings::default()
            }),
            None,
            None,
            None,
        )
        .await
        .expect("lazy credentials do not prevent session creation");
    let handles = harness.host.local_handles(&session).await.expect("handles");
    let (model_key, base_url) = {
        let config = handles
            .run_config
            .lock()
            .expect("run config mutex poisoned");
        (
            config.main.model_key.clone(),
            config.main.model_info.base_url.clone(),
        )
    };
    assert_eq!(model_key, ("openai".into(), "gpt-catalog".into()));
    assert_eq!(base_url, "https://override.example/v1");
    harness.host.shutdown().await;
}

/// A session that is only on disk materializes when a client attaches it,
/// and its backfill carries the recorded turn.
#[tokio::test]
async fn attaching_a_known_session_materializes_it() {
    let harness = Harness::new(vec![finalized_text_message("recorded answer")]);
    let session = harness.create().await;
    let mut stream = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "hi").await;
    until_idle(&mut stream.stream).await;
    drop(stream);
    harness.host.shutdown().await;

    // A fresh host over the same store knows the session only from disk.
    let revived = harness.revive(Vec::new());
    let listed = revived.host.sessions().await.expect("sessions");
    let summary = listed
        .sessions
        .iter()
        .find(|entry| entry.id == session)
        .expect("the session is listed from disk");
    assert!(!summary.live, "it is not materialized yet");

    let client = Client::attach(&revived.host, &session).await;
    assert!(
        format!("{:?}", client.canonical()).contains("recorded answer"),
        "the backfill carries the recorded turn",
    );
    assert!(
        revived
            .host
            .sessions()
            .await
            .expect("sessions")
            .sessions
            .iter()
            .any(|entry| entry.id == session && entry.live),
        "attaching materialized it",
    );
    drop(client);
    revived.host.shutdown().await;
}

/// A command naming a known-on-disk session materializes it too.
#[tokio::test]
async fn commanding_a_known_session_materializes_it() {
    let harness = Harness::new(vec![finalized_text_message("first")]);
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "hi").await;
    client.pump_until_idle().await;
    drop(client);
    harness.host.shutdown().await;

    let revived = harness.revive(vec![finalized_text_message("second")]);
    revived
        .host
        .command(&session, Command::Queue(QueueOp::Clear))
        .await
        .expect("a queue command materializes the session");
    assert!(
        revived
            .host
            .sessions()
            .await
            .expect("sessions")
            .sessions
            .iter()
            .any(|entry| entry.id == session && entry.live),
    );
    revived.host.shutdown().await;
}

/// An unknown session is a 404-shaped error, not a materialization.
#[tokio::test]
async fn an_unknown_session_is_refused() {
    let harness = Harness::new(Vec::new());
    let err = harness
        .host
        .command("not-a-session", prompt("hi"))
        .await
        .expect_err("unknown sessions are refused");
    assert!(matches!(err, HostError::UnknownSession(_)), "got {err:?}");
    harness.host.shutdown().await;
}

/// An id that could never name a log in this store is refused at every
/// entry point, and refused off its own shape: it does not reach the store
/// at all.
///
/// The stream route is the one entry point whose refusal is per session
/// rather than per request, so it has its own test
/// ([`an_attach_refuses_an_ungrammatical_id_without_asking_the_store`]) and
/// stays out of the directory-read budget below, which an attach spends on
/// its own account as an enumeration point.
///
/// One of the ids points at a real, readable log just outside the store, so
/// the refusal cannot be the file simply not being there.
#[tokio::test]
async fn an_id_that_is_not_a_session_id_never_reaches_the_store() {
    let harness = Harness::new(Vec::new());
    // This is a session file the store would find if an id could name it.
    let outside = harness._dir.path().join("elsewhere");
    std::fs::create_dir_all(&outside).expect("a directory beside the store");
    std::fs::write(outside.join("reachable.jsonl"), "").expect("a log outside the store");

    // Taken after construction's enumeration, so the assertions below measure
    // what these calls added.
    let reads = harness.host.store_listings();
    let lookups = harness.host.store_membership_lookups();

    for id in [
        "",
        "..",
        "../elsewhere/reachable",
        "a/b",
        "sneaky.jsonl",
        "hé",
    ] {
        let err = harness
            .host
            .command(id, prompt("hi"))
            .await
            .expect_err("a command names no path");
        assert!(
            matches!(err, HostError::UnknownSession(_)),
            "{id:?}: {err:?}"
        );

        let err = harness
            .host
            .task_output(id, 1, 0)
            .await
            .err()
            .expect("a read names no path");
        assert!(
            matches!(err, HostError::UnknownSession(_)),
            "{id:?}: {err:?}"
        );

        let err = harness
            .host
            .tree(id)
            .await
            .err()
            .expect("the tree read names no path");
        assert!(
            matches!(err, HostError::UnknownSession(_)),
            "{id:?}: {err:?}"
        );
    }

    assert_eq!(
        harness.host.store_membership_lookups(),
        lookups,
        "a refusal off the id's own shape put no question to the store",
    );
    assert_eq!(
        harness.host.store_listings(),
        reads,
        "and read no directory to reach it",
    );

    // The same store answers a well-formed id, so the refusals above are the
    // grammar rather than a host that refuses everything.
    let session = harness.create().await;
    harness
        .host
        .tree(&session)
        .await
        .expect("a well-formed id is served");
    harness.host.shutdown().await;
}

/// A session named twice is a malformed request: the client contract is one
/// block per named session, and the second block would open a phase the
/// client is not expecting and quiesce state it just applied.
#[tokio::test]
async fn an_attach_refuses_a_duplicate() {
    let harness = Harness::new(Vec::new());
    let first = harness.create().await;

    let err = harness
        .host
        .attach(&[
            AttachRequest {
                session: first.clone(),
                cursor: None,
            },
            AttachRequest {
                session: first.clone(),
                cursor: None,
            },
        ])
        .await
        .err()
        .expect("a session named twice is refused");
    assert!(matches!(err, HostError::Invalid(_)), "got {err:?}");

    // A session the host cannot resolve is refused on the stream rather than
    // as the request.
    let mut stream = harness
        .host
        .attach(&[AttachRequest {
            session: "not-a-session".to_string(),
            cursor: None,
        }])
        .await
        .expect("a stream naming only an unknown session still opens");
    let refusal = frames_until(&mut stream, "the refusal", |frame| {
        matches!(frame, Frame::Error { .. })
    })
    .await;
    assert!(
        matches!(
            refusal.last(),
            Some(Frame::Error { session, code, .. })
                if session == "not-a-session" && code == "unknown_session",
        ),
        "got {refusal:?}",
    );
    harness.host.shutdown().await;
}

/// A stream never fails wholesale over one bad session: every
/// session it names gets either its attach block or a session-scoped `error`
/// frame, and the rest are served in order.
///
/// Failing the whole request instead would cost a client every healthy
/// session it named over one id that is gone.
#[tokio::test]
async fn an_attach_refuses_a_session_it_cannot_resolve_and_serves_the_rest() {
    let harness = Harness::new(Vec::new());
    let first = harness.create().await;
    let second = harness.create().await;
    // A readable log just outside the store, so the grammar's refusal below
    // cannot be the file simply not being there.
    let outside = harness._dir.path().join("elsewhere");
    std::fs::create_dir_all(&outside).expect("a directory beside the store");
    std::fs::write(outside.join("reachable.jsonl"), "").expect("a log outside the store");

    let mut stream = harness
        .host
        .attach(&[
            attach_request(&first),
            // In the store's grammar, and not in the store.
            attach_request("20260101-000000-000"),
            // Not in the store's grammar at all.
            attach_request("../elsewhere/reachable"),
            attach_request(&second),
        ])
        .await
        .expect("the stream opens");

    let frames = frames_until(
        &mut stream,
        "the last session's block",
        |frame| matches!(frame, Frame::CaughtUp { session, .. } if *session == second),
    )
    .await;
    let answers: Vec<(&str, &str)> = frames
        .iter()
        .filter_map(|frame| match frame {
            // Each block says it opens: that is how a client recognizes one.
            Frame::State {
                session,
                opens_block: true,
                ..
            } => Some(("state", session.as_str())),
            Frame::CaughtUp { session, .. } => Some(("caught_up", session.as_str())),
            Frame::Error { session, code, .. } => Some((code.as_str(), session.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(
        answers,
        vec![
            ("state", first.as_str()),
            ("caught_up", first.as_str()),
            ("unknown_session", "20260101-000000-000"),
            ("unknown_session", "../elsewhere/reachable"),
            ("state", second.as_str()),
            ("caught_up", second.as_str()),
        ],
        "one answer per named session, each in the position it was named in",
    );
    let messages: Vec<&str> = frames
        .iter()
        .filter_map(|frame| match frame {
            Frame::Error { message, .. } => Some(message.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        messages
            .iter()
            .all(|message| message.contains("unknown session")),
        "a refusal carries the sentence a client renders: {messages:?}",
    );

    // The refused ids are not attached, so nothing this host later publishes
    // for them may reach this stream (see the locked-session test below).
    assert!(
        outside.join("reachable.jsonl").is_file(),
        "the traversal target is still there, untouched",
    );
    harness.host.shutdown().await;
}

/// A session an attach refused is taken back off that stream's attach set.
///
/// The subscriber is registered for every session its request names before any
/// of them is resolved, which is what makes an attach in flight count as use.
/// A session that then turned out to be unservable has to come back out: this
/// host may hold it later, for somebody else, and its frames are undroppable
/// by class, so they would count against a bound this client never asked to
/// spend and could evict it over traffic it never asked for.
///
/// A lock conflict is the refusal that can be undone from outside, which is
/// what makes this reachable at all: an id nothing could ever resolve stays
/// unresolvable, so it would prove nothing.
#[tokio::test]
async fn a_refused_session_stays_off_the_streams_attach_set() {
    let harness = Harness::new(vec![finalized_text_message("on the record")]);
    let session = harness.create().await;
    // Punctuate the log so the session is discoverable on disk, then let this
    // host go, so the only thing holding it is the rival lock below.
    let mut writer = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "hi").await;
    writer.pump_until_idle().await;
    drop(writer);
    harness.host.shutdown().await;

    let held = SessionLock::try_acquire(&harness.persistence, &session, "a-rival-writer")
        .expect("try_acquire")
        .expect("the lock is free once the host tore the session down");
    let host = harness.revive(vec![finalized_text_message("after the lock")]);

    let mut refused = host
        .host
        .attach(&[attach_request(&session)])
        .await
        .expect("the stream opens");
    let refusal = frames_until(&mut refused, "the refusal", |frame| {
        matches!(frame, Frame::Error { .. })
    })
    .await;
    let Some(Frame::Error { code, message, .. }) = refusal.last() else {
        panic!("a locked session is refused on the stream: {refusal:?}");
    };
    assert_eq!(code, "locked", "{message}");

    // The rival lets go, so the very session that was refused is now one this
    // host can hold. A second client takes it, and its frames must reach that
    // client alone.
    drop(held);
    let mut served = Client::attach(&host.host, &session).await;
    host.prompt(&session, "again").await;
    let live = served.pump_until_idle().await;
    assert!(
        live.iter().any(|frame| frame.durable_seq().is_some()),
        "the second client was served nothing durable, so this measures \
         nothing: {live:?}",
    );

    // The fan-out offers a frame to every subscriber under one lock, so a
    // frame the second stream has is one the first would already hold.
    let leaked = drained(&mut refused);
    assert!(
        only(leaked.clone(), &session).is_empty(),
        "a session this stream was refused reached it anyway: {leaked:?}",
    );
    host.host.shutdown().await;
}

/// A writer in another process holding one session's advisory lock.
///
/// An owning guard, because every assertion between taking the lock and
/// releasing it can fail: a bare child would be left holding the lock, and
/// holding the test harness's stdio, for as long as its sleep runs. Its output
/// goes to null for the same reason, a leaked child that owns a pipe is a
/// harness that never sees EOF.
struct RivalWriter(std::process::Child);

impl RivalWriter {
    /// Take `session`'s lock in a subprocess, returning once it is held.
    ///
    /// `exec` twice over, so the pid this holds is the one owning the
    /// descriptor: killing a shell that forked the sleep would leave the lock
    /// held by the child. `<>` rather than `>` so opening the file does not
    /// truncate the holder record, and the record is written under the won lock
    /// exactly as a host writes its own. A rival that recorded nothing is a
    /// different case: the sweep's filter reads it free, which the spec allows
    /// and an attempt corrects.
    async fn holding(persistence: &ProjectSessions, session: &str) -> Self {
        let lock = persistence
            .sessions_dir()
            .join("locks")
            .join(format!("{session}.lock"));
        let child = std::process::Command::new("sh")
            .args([
                "-c",
                r#"exec 9<>"$1"; flock -x 9; printf '%s a-rival-writer
' $$ >&9; exec sleep 600"#,
                "sh",
                &lock.to_string_lossy(),
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn a rival writer");
        let rival = Self(child);
        for _ in 0..100 {
            if SessionLock::is_held(persistence, session).expect("probe") {
                return rival;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the rival never took the lock, so nothing measured against it means anything");
    }

    /// Kill it without letting it release, which is what a crash is.
    fn crash(mut self) {
        self.0.kill().expect("kill the rival");
        self.0.wait().expect("reap the rival");
    }
}

impl Drop for RivalWriter {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The tick asks about the sessions the host publishes as locked and nothing
/// else, so a host with no rival anywhere pays a set check per tick.
///
/// Both halves are needed and neither is enough. That no probe happens over an
/// empty set is also what a tick that never runs looks like, so the second half
/// takes the set off empty and watches the probes start, which is the same tick
/// proving it was alive for the first half.
#[tokio::test]
async fn the_tick_probes_nothing_until_something_is_held() {
    let harness = Harness::new(vec![finalized_text_message("on the record")]);
    let session = harness.create().await;
    let mut writer = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "hi").await;
    writer.pump_until_idle().await;
    drop(writer);

    assert!(
        !harness
            .host
            .published_directory()
            .await
            .sessions
            .iter()
            .any(|row| row.locked),
        "a session already reads locked, so the quiet below is not an empty \
         set's and this test measures nothing",
    );
    let settled = harness.host.store_lock_probes();
    // Only the probe windows use virtual time. Subprocess lock acquisition and
    // session setup must make progress on the real scheduler.
    tokio::time::pause();
    tokio::time::sleep(LOCK_PROBE_TICK * 3).await;
    tokio::time::resume();
    assert_eq!(
        harness.host.store_lock_probes(),
        settled,
        "the tick probed a store where this host holds every lock there is",
    );

    // Off empty: a rival takes the session this host just released, and the
    // refusal that follows publishes the bit the tick then watches.
    harness.host.shutdown().await;
    let rival = RivalWriter::holding(&harness.persistence, &session).await;
    let host = harness.revive(vec![finalized_text_message("after the lock")]);
    drop(host.host.attach(&[attach_request(&session)]).await);
    assert!(
        host.host
            .published_directory()
            .await
            .sessions
            .iter()
            .any(|row| row.id == session && row.locked),
        "the refusal did not publish the hold, so the tick has nothing to ask \
         about and the probes below would stay flat for the wrong reason",
    );

    let armed = host.host.store_lock_probes();
    tokio::time::pause();
    tokio::time::sleep(LOCK_PROBE_TICK * 3).await;
    tokio::time::resume();
    assert!(
        host.host.store_lock_probes() > armed,
        "the tick never asked about a session this host publishes as locked, so \
         the flat count above says nothing about the empty set",
    );
    drop(rival);
    host.host.shutdown().await;
}

/// A rival that crashes frees the lock with no event of any kind, and the row
/// still stops claiming it is held.
///
/// The crash path is the whole reason the bit is kept current by a probe rather
/// than by watching the lock directory: a clean release truncates the holder
/// record, which is a file event, but a crash releases by closing a descriptor,
/// which is not. So this holds the flock in a real subprocess and kills it
/// without letting it release, leaving the record behind exactly as a crash
/// does, and nothing but the probe tick can notice.
///
/// Deliberately no enumeration point after the kill: a `sessions()` call would
/// sweep the locks and clear the bit for the wrong reason.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: 2s lock probe tick after a rival process crash"
)]
async fn a_crashed_rivals_hold_falls_away_on_its_own() {
    let harness = Harness::new(vec![finalized_text_message("on the record")]);
    let session = harness.create().await;
    let mut writer = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "hi").await;
    writer.pump_until_idle().await;
    drop(writer);
    harness.host.shutdown().await;

    let rival = RivalWriter::holding(&harness.persistence, &session).await;
    let host = harness.revive(vec![finalized_text_message("after the lock")]);

    // The refusal is the rising edge, and the listing below is the last
    // enumeration point this test allows itself.
    drop(host.host.attach(&[attach_request(&session)]).await);
    let row = |list: aj_wire::SessionList| {
        list.sessions
            .into_iter()
            .find(|row| row.id == session)
            .expect("the session is in the directory")
    };
    let held = row(host.host.sessions().await.expect("sessions"));
    assert!(
        held.locked,
        "the refusal did not publish the rival's hold, so the fall below would \
         be from a bit that was never set",
    );
    // The rival dies without releasing. The record it wrote stays behind, which
    // is what makes this a crash rather than a release.
    rival.crash();
    assert!(
        SessionLock::holder(&harness.persistence, &session).is_some(),
        "a clean release clears the holder record, so this is not the crash \
         path and the test measures the wrong thing",
    );

    let mut released = None;
    for _ in 0..100 {
        // Reads what the host publishes without enumerating, so the sweep
        // cannot be what clears the bit.
        let published = row(host.host.published_directory().await);
        if !published.locked {
            released = Some(published);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    released.expect(
        "a crashed rival's hold is published forever: nothing tells this host \
         the lock was freed, so only a probe can find out",
    );
    host.host.shutdown().await;
}

/// The `locked` bit through the real host, end to end: a rival's
/// hold reaches the session's row, and the host's own hold never does.
///
/// The row is read from the host's directory rather than from the cache,
/// because what the client is owed is the field on the wire.
#[tokio::test]
async fn a_rival_writers_hold_reaches_the_row() {
    let harness = Harness::new(vec![finalized_text_message("on the record")]);
    let session = harness.create().await;
    let mut writer = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "hi").await;
    writer.pump_until_idle().await;

    let row = |list: aj_wire::SessionList| {
        list.sessions
            .into_iter()
            .find(|row| row.id == session)
            .expect("the session is in the directory")
    };

    // While this host holds it, which is the one case that must never read
    // locked: `flock` belongs to the open file description, so a naive probe
    // of our own lock would say held.
    let mine = row(harness.host.sessions().await.expect("sessions"));
    assert!(mine.live, "the fixture must hold the session live here");
    assert!(!mine.locked, "the host published its own hold as a rival's");

    drop(writer);
    harness.host.shutdown().await;
    let held = SessionLock::try_acquire(&harness.persistence, &session, "a-rival-writer")
        .expect("try_acquire")
        .expect("the lock is free once the host tore the session down");
    let host = harness.revive(vec![finalized_text_message("after the lock")]);

    let rivals = row(host.host.sessions().await.expect("sessions"));
    assert!(
        !rivals.live,
        "the revived host must not hold the session, or the bit below is its own",
    );
    assert!(
        rivals.locked,
        "a session a rival writer holds reads locked on the row",
    );

    // The rival lets go. The bit falls at the next enumeration point, which
    // this listing is.
    drop(held);
    assert!(
        !row(host.host.sessions().await.expect("sessions")).locked,
        "the release left the row claiming a holder that is gone",
    );

    // And a session this host has taken reads unheld, the live-row rule again
    // on a row that was locked a moment ago.
    let served = Client::attach(&host.host, &session).await;
    let taken = row(host.host.sessions().await.expect("sessions"));
    assert!(taken.live, "the attach must have materialized the session");
    assert!(!taken.locked, "a session this host now holds reads locked");
    drop(served);
    host.host.shutdown().await;
}

/// The wire boundary's id grammar outlives the per-session refusal (spec
/// 6.2): an id this store could never hold is now refused on the stream
/// instead of as the request, and it still reaches no path and no store
/// lookup on the way.
#[tokio::test]
async fn an_attach_refuses_an_ungrammatical_id_without_asking_the_store() {
    let harness = Harness::new(Vec::new());
    let outside = harness._dir.path().join("elsewhere");
    std::fs::create_dir_all(&outside).expect("a directory beside the store");
    std::fs::write(outside.join("reachable.jsonl"), "").expect("a log outside the store");
    // Taken after construction's own enumeration, so this measures the attach.
    let lookups = harness.host.store_membership_lookups();

    let ids = [
        "",
        "..",
        "../elsewhere/reachable",
        "a/b",
        "sneaky.jsonl",
        "hé",
    ];
    let mut stream = harness
        .host
        .attach(&ids.map(attach_request))
        .await
        .expect("a stream naming only ungrammatical ids still opens");

    assert_eq!(
        harness.host.store_membership_lookups(),
        lookups,
        "a refusal off the id's own shape put no question to the store",
    );
    let refused = frames_until(
        &mut stream,
        "one refusal per id",
        |frame| matches!(frame, Frame::Error { session, .. } if session == "hé"),
    )
    .await;
    assert_eq!(
        refused
            .iter()
            .filter_map(|frame| match frame {
                Frame::Error { session, code, .. } if code == "unknown_session" => {
                    Some(session.as_str())
                }
                _ => None,
            })
            .collect::<Vec<_>>(),
        ids,
        "every id the grammar refuses is refused on the stream",
    );
    assert!(
        outside.join("reachable.jsonl").is_file(),
        "the traversal target is still there, untouched",
    );
    harness.host.shutdown().await;
}

#[tokio::test]
async fn a_large_attach_block_is_not_preloaded_before_attach_returns() {
    let mut calling = finalized_text_message("checking many things");
    calling.stop_reason = StopReason::ToolUse;
    // Enough results that the block's entries take several frames.
    for n in 0..200 {
        calling.content.push(AssistantContent::ToolCall(ToolCall {
            is_raw: false,
            id: format!("call-{n}"),
            name: "get_goal".into(),
            arguments: serde_json::json!({}),
        }));
    }
    let harness = Harness::new(vec![calling, finalized_text_message("done")]);
    let session = harness.create().await;
    harness.prompt(&session, "check").await;
    bounded("the staged turn to settle", async {
        loop {
            let quiet = harness
                .host
                .sessions()
                .await
                .expect("sessions")
                .sessions
                .iter()
                .find(|summary| summary.id == session)
                .is_some_and(|summary| !summary.working);
            if quiet {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;

    let mut attachment = harness
        .host
        .attach(&[AttachRequest {
            session,
            cursor: None,
        }])
        .await
        .expect("attach");
    let mut block = drained(&mut attachment);
    assert!(
        block.len() <= 1,
        "the capacity-one producer cannot preload the backfill: {} frames",
        block.len(),
    );
    block.extend(
        frames_until(&mut attachment, "the producer-paced caught_up", |frame| {
            matches!(frame, Frame::CaughtUp { .. })
        })
        .await,
    );
    assert!(
        placed(&block).len() > 200 && block.len() > 4,
        "the test built a block of several frames: {} entries in {} frames",
        placed(&block).len(),
        block.len(),
    );
    harness.host.shutdown().await;
}

/// The store's host id is claimed atomically, so two hosts starting in one
/// store cannot both mint one: the store would be advertised under two ids
/// and a gateway would see one working directory as two hosts.
#[tokio::test]
async fn the_host_id_is_claimed_not_written_over() {
    let harness = Harness::new(Vec::new());
    let path = harness.persistence.sessions_dir().join("host-id");
    let minted = harness.host.hello().host_id;
    assert_eq!(
        std::fs::read_to_string(&path)
            .expect("the id was written")
            .trim(),
        minted,
        "the id in the store is the one this host reports",
    );

    // Every later host over the store adopts it rather than minting.
    for _ in 0..2 {
        let revived = harness.revive(Vec::new());
        assert_eq!(revived.host.hello().host_id, minted);
        revived.host.shutdown().await;
    }

    // A blank file is a crashed mint. Overwriting it would reopen the race
    // the claim closes, so it is refused loudly instead.
    std::fs::write(&path, "\n").expect("blank the id");
    let err = SessionHost::new(HostSetup {
        config: Arc::new(StdMutex::new(Config::default())),
        layers: Arc::new(StdMutex::new(ConfigLayers {
            user: Config::default(),
            project: ConfigLayer::default(),
            project_path: None,
            writes: Default::default(),
        })),
        catalog: Arc::new(Vec::new()),
        defaults: RunConfigDefaults::fixed(snapshot(scripted(Vec::new(), 0, Duration::ZERO))),
        restore: None,
        persistence: harness.persistence.clone(),
        auth: AuthStorage::for_test(harness._dir.path().join("auth.json")),
        working_directory: harness._dir.path().to_path_buf(),
        name: None,
        idle_grace: None,
        live_capacity: None,
        list_coalesce: Some(LIST_WINDOW),
    })
    .err()
    .expect("a blank host id is refused");
    assert!(err.to_string().contains("empty"), "got {err}");
    harness.host.shutdown().await;
}

/// A host states a name for a reader beside the id it is addressed by: what
/// it was given, else one it derives from the working directory it serves.
///
/// The id keeps its job either way. A name is a label, and a host that could
/// not make one reports none rather than a placeholder.
#[tokio::test]
async fn a_host_reports_the_name_it_was_given_or_derives_one() {
    let harness = Harness::new(Vec::new());
    let hello = harness.host.hello();
    let derived = hello.name.expect("a host with no name given derives one");
    let directory = harness
        ._dir
        .path()
        .file_name()
        .expect("the temp directory has a name")
        .to_string_lossy()
        .into_owned();
    assert!(
        derived.ends_with(&directory),
        "{derived:?} is this host's own working directory, not a constant",
    );

    let named = |name: Option<&str>, working_directory: PathBuf| {
        SessionHost::new(HostSetup {
            config: Arc::new(StdMutex::new(Config::default())),
            layers: Arc::new(StdMutex::new(ConfigLayers {
                user: Config::default(),
                project: ConfigLayer::default(),
                project_path: None,
                writes: Default::default(),
            })),
            catalog: Arc::new(Vec::new()),
            defaults: RunConfigDefaults::fixed(snapshot(scripted(Vec::new(), 0, Duration::ZERO))),
            restore: None,
            persistence: harness.persistence.clone(),
            auth: AuthStorage::for_test(harness._dir.path().join("auth.json")),
            working_directory,
            name: name.map(str::to_string),
            idle_grace: None,
            live_capacity: None,
            list_coalesce: Some(LIST_WINDOW),
        })
        .expect("a host over the claimed store")
    };

    let stated = named(Some("the-fleet-host"), harness._dir.path().to_path_buf());
    assert_eq!(
        stated.hello().name.as_deref(),
        Some("the-fleet-host"),
        "a stated name is reported as stated, and the derivation stays out of it",
    );

    // Nothing reads or creates this path: the host only renders it.
    let home = aj_conf::home_dir().expect("$HOME is set, or the reading below measures nothing");
    let under_home = named(None, home.join("work/aj"));
    assert_eq!(
        under_home.hello().name.as_deref(),
        Some("~/work/aj"),
        "a host under home is named the way its operator writes the path",
    );

    let illegal = named(Some("two\nlines"), harness._dir.path().to_path_buf());
    let fallback = illegal.hello().name.expect("a name is still derived");
    assert!(
        fallback.ends_with(&directory),
        "a name no peer would render is dropped for the derivation, not passed on: {fallback:?}",
    );

    illegal.shutdown().await;
    under_home.shutdown().await;
    stated.shutdown().await;
    harness.host.shutdown().await;
}

// ---------------------------------------------------------------------------
// 2. Two concurrent sessions
// ---------------------------------------------------------------------------

/// Two live sessions on one host run their own turns: their frames carry
/// their own ids, their epochs differ, their seqs are independent, and
/// neither session's model bundle or prompt-cache key reaches the other.
#[tokio::test]
async fn two_sessions_on_one_host_stay_independent() {
    let harness = Harness::new(Vec::new());
    let first = harness.create().await;
    let second = harness.create().await;
    assert_ne!(first, second);
    harness
        .install_script(&first, vec![finalized_text_message("from the first")])
        .await;
    harness
        .install_script(&second, vec![finalized_text_message("from the second")])
        .await;

    let mut one = Client::attach(&harness.host, &first).await;
    let mut two = Client::attach(&harness.host, &second).await;

    harness.prompt(&first, "hi").await;
    harness.prompt(&second, "hi").await;
    let first_frames = only(until_idle(&mut one.stream).await, &first);
    let second_frames = only(until_idle(&mut two.stream).await, &second);

    assert_eq!(assistant_text(&first_frames), "from the first");
    assert_eq!(assistant_text(&second_frames), "from the second");
    assert_ne!(
        epoch_of(&first_frames),
        epoch_of(&second_frames),
        "each materialization mints its own epoch",
    );

    // Per-session seqs: each session's first durable entry is its own
    // position 1..n in its own log, not a host-wide counter.
    for (session, frames) in [(&first, &first_frames), (&second, &second_frames)] {
        let handles = harness
            .host
            .local_handles(session)
            .await
            .expect("live session");
        let log = handles.log.lock().await;
        for (seq, entry_id) in durable(frames) {
            let index = usize::try_from(seq).expect("seq fits usize") - 1;
            let entry = log
                .all()
                .entries_in_order()
                .get(index)
                .map(|entry| entry.id.clone())
                .unwrap_or_else(|| panic!("no entry at position {seq}"));
            assert_eq!(entry, entry_id, "seq {seq} names its own log's entry");
        }
    }

    // The prompt-cache key is the session's own id, which is exactly what
    // one shared run-config snapshot used to get wrong.
    for session in [&first, &second] {
        let handles = harness
            .host
            .local_handles(session)
            .await
            .expect("live session");
        let cfg = handles
            .run_config
            .lock()
            .expect("run config mutex poisoned");
        assert_eq!(cfg.session_id.as_deref(), Some(session.as_str()));
        assert_eq!(
            cfg.main.stream_options.session_id.as_deref(),
            Some(session.as_str())
        );
    }

    // And a settings change in one session leaves the other's alone.
    harness
        .host
        .command(
            &first,
            Command::Settings(SettingsChange {
                agent: AgentId::Main,
                persist: PersistAction::None,
                axis: SettingsAxis::Thinking(Some(aj_models::ThinkingConfig::High)),
            }),
        )
        .await
        .expect("thinking change");
    assert!(
        thinking(&harness.host, &first).await.is_some(),
        "the change landed",
    );
    assert!(
        thinking(&harness.host, &second).await.is_none(),
        "and did not leak into the other session",
    );
    harness.host.shutdown().await;
}

/// A stream sees nothing at all from a session it did not attach, not even
/// that session's durable and reliable-transient frames. Only its
/// row in the directory travels.
///
/// The rule is what keeps a busy session a client never asked for from
/// filling that client's bounded queue and evicting it.
#[tokio::test]
async fn a_stream_sees_nothing_from_a_session_it_did_not_attach() {
    let harness = Harness::new(Vec::new());
    let watched = harness.create().await;
    let other = harness.create().await;
    harness
        .install_script(&watched, vec![finalized_text_message("watched")])
        .await;
    harness
        .install_script(&other, vec![finalized_text_message("unwatched")])
        .await;

    let mut client = Client::attach(&harness.host, &watched).await;
    // Attached before the prompt, so this client can tell when the turn it
    // is not watching has finished.
    let mut elsewhere = Client::attach(&harness.host, &other).await;

    // A whole turn on the session `client` did not attach, run to completion.
    harness.prompt(&other, "hi").await;
    elsewhere.pump_until_idle().await;
    drop(elsewhere);

    harness.prompt(&watched, "hi").await;
    let frames = client.pump_until_idle().await;
    let frames: Vec<Frame> = frames
        .into_iter()
        .chain(list_publisher_windows(&mut client.stream).await)
        .collect();

    assert!(
        !frames
            .iter()
            .any(|frame| frame.session() == Some(other.as_str())),
        "the unattached session put a frame on the stream",
    );
    assert_eq!(assistant_text(&only(frames.clone(), &watched)), "watched");
    // Its row is still in the directory, which is where attention for an
    // unattached session comes from.
    let listed = directories(&frames)
        .last()
        .cloned()
        .expect("a directory reached the stream");
    assert!(
        listed.iter().any(|row| row.id == other),
        "the unattached session is missing from the directory",
    );
    harness.host.shutdown().await;
}

// ---------------------------------------------------------------------------
// 3. Seq assignment against the log
// ---------------------------------------------------------------------------

/// Every entry a frame carries has the seq and the id of the log entry at
/// that position, including while a background sub-agent appends
/// concurrently with the main agent.
#[tokio::test]
async fn entries_frames_name_the_log_entry_at_their_append_position() {
    let harness = Harness::new(background_sub_turn());
    let session = harness.create().await;
    let mut stream = harness
        .host
        .attach(&[AttachRequest {
            session: session.clone(),
            cursor: None,
        }])
        .await
        .expect("attach");
    frames_until(&mut stream, "caught_up", |frame| {
        matches!(frame, Frame::CaughtUp { .. })
    })
    .await;

    harness.prompt(&session, "delegate it").await;
    let mut frames = until_idle(&mut stream).await;
    // The background sub-agent outlives the parent turn: its completion
    // notice wakes the parent for one more turn, so settling twice covers
    // the sub's own appends as well as the parent's.
    frames.extend(settle(&harness, &session, &mut stream).await);

    let tagged = durable(&frames);
    assert!(
        tagged.len() >= 5,
        "the run wrote several entries: {tagged:?}"
    );
    let seqs: Vec<u64> = tagged.iter().map(|(seq, _)| *seq).collect();
    assert!(
        seqs.windows(2).all(|pair| pair[0] < pair[1]),
        "strictly increasing per stream even with interleaved appends: {seqs:?}",
    );

    let handles = harness
        .host
        .local_handles(&session)
        .await
        .expect("live session");
    let log = handles.log.lock().await;
    let all = log.all();
    let entries = all.entries_in_order();
    for (seq, entry_id) in &tagged {
        let index = usize::try_from(*seq).expect("seq fits usize") - 1;
        assert_eq!(
            entries.get(index).map(|entry| entry.id.as_str()),
            Some(entry_id.as_str()),
            "seq {seq} is the position of {entry_id}",
        );
    }
    // Both agents appended, so the check above spans two threads.
    assert!(
        entries.iter().any(|entry| entry.agent_id == Some(1)),
        "the background sub-agent wrote to the log",
    );
    drop(log);
    harness.host.shutdown().await;
}

// ---------------------------------------------------------------------------
// 4 + 5. Epochs and head switching
// ---------------------------------------------------------------------------

/// Appends leave the epoch alone. A head switch waits for an empty queue,
/// replaces the epoch, and emits `reset`.
#[tokio::test]
async fn a_head_switch_replaces_the_epoch_and_resets_the_stream() {
    let harness = Harness::new(vec![
        finalized_text_message("first answer"),
        finalized_text_message("second answer"),
    ]);
    let session = harness.create().await;
    let mut stream = harness
        .host
        .attach(&[AttachRequest {
            session: session.clone(),
            cursor: None,
        }])
        .await
        .expect("attach");
    let block = frames_until(&mut stream, "caught_up", |frame| {
        matches!(frame, Frame::CaughtUp { .. })
    })
    .await;
    let epoch = epoch_of(&block);

    harness.prompt(&session, "one").await;
    let first = until_idle(&mut stream).await;
    assert_eq!(epoch_of(&first), epoch, "an append keeps the epoch");
    harness.prompt(&session, "two").await;
    let second = until_idle(&mut stream).await;
    assert_eq!(epoch_of(&second), epoch, "still the same materialization");

    // Branch at the first user message's parent: the head after turn one.
    let head = {
        let handles = harness
            .host
            .local_handles(&session)
            .await
            .expect("live session");
        let log = handles.log.lock().await;
        let head = log.head().cloned().expect("a head");
        let branch = log.all().linearize(&head, AgentId::Main);
        branch
            .entries()
            .iter()
            .rev()
            .nth(2)
            .expect("an earlier entry")
            .id
            .clone()
    };

    // A queued message holds the head: it was accepted on this branch.
    // Enqueued through the in-process handles rather than through a
    // command, because an idle session runs a prompt instead of queueing
    // it and this session has to stay idle for the switch to be allowed at
    // all.
    let handles = harness
        .host
        .local_handles(&session)
        .await
        .expect("live session");
    queue_follow_up(&handles.journal, AgentId::Main, "leftover").await;
    let switch = || Command::Head {
        changes: Default::default(),
        target: HeadTarget::Entry(head.clone()),
    };
    let refused = harness.host.command(&session, switch()).await;
    let said = refused.expect_err("a queued message waits").to_string();
    assert!(said.contains("withdraw it"), "{said}");
    assert_ne!(handles.log.lock().await.head(), Some(&head));
    let remove = Command::Queue(QueueOp::Remove {
        agent: AgentId::Main,
    });
    harness.host.command(&session, remove).await.unwrap();
    let _ = drained(&mut stream);

    harness
        .host
        .command(&session, switch())
        .await
        .expect("head switch on a quiesced session");

    let frames = frames_until(&mut stream, "the reset frame", |frame| {
        matches!(frame, Frame::Reset { .. })
    })
    .await;
    assert!(
        frames
            .iter()
            .any(|frame| matches!(frame, Frame::Reset { session: s, .. } if *s == session)),
    );
    let after = frames_until(&mut stream, "a state frame under the new epoch", |frame| {
        matches!(frame, Frame::State { .. })
    })
    .await;
    assert_ne!(epoch_of(&after), epoch, "a head switch mints a fresh epoch",);
    assert_eq!(
        handles.log.lock().await.head().cloned(),
        Some(head),
        "the log head moved",
    );
    harness.host.shutdown().await;
}

/// What a head switch itself appends belongs to the branch it lands on, so
/// it is published under the new epoch. A client of the epoch being left
/// drops it, and reads it after the `reset` instead of showing rows of the
/// new branch in the transcript it is about to discard.
#[tokio::test]
async fn what_a_head_switch_appends_is_published_under_the_new_epoch() {
    let harness = Harness::new(vec![finalized_text_message("answer")]);
    let session = harness.create().await;
    let mut stream = harness
        .host
        .attach(&[attach_request(&session)])
        .await
        .expect("attach");
    // Past the block first: it opens with a `state` frame that reads idle
    // when it is served before the prompt, which `until_idle` would take
    // for the turn's end.
    frames_until(&mut stream, "caught_up", |frame| {
        matches!(frame, Frame::CaughtUp { .. })
    })
    .await;
    harness.prompt(&session, "one").await;
    let left = epoch_of(&until_idle(&mut stream).await);
    let handles = harness.host.local_handles(&session).await.expect("live");
    let head = handles.log.lock().await.head().cloned().expect("a head");
    let _ = drained(&mut stream);

    // The head stays on its stored thread, so the change is committed
    // by the switch and not held in a draft.
    let switch = Command::Head {
        target: HeadTarget::Entry(head),
        changes: aj_wire::BranchChanges {
            env: BTreeMap::from([("BRANCH".into(), Some("landed".into()))]),
            ..Default::default()
        },
    };
    harness
        .host
        .command(&session, switch)
        .await
        .expect("switch");
    let frames = frames_until(&mut stream, "the reset frame", |frame| {
        matches!(frame, Frame::Reset { .. })
    })
    .await;
    let after = frames_until(&mut stream, "a state frame under the new epoch", |frame| {
        matches!(frame, Frame::State { .. })
    })
    .await;
    let landed = epoch_of(&after);
    assert_ne!(landed, left);

    let published: Vec<_> = frames
        .iter()
        .filter_map(|frame| match frame {
            Frame::Entries { epoch, .. } => Some(epoch.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(published, [landed], "the switch's entry, once");
    harness.host.shutdown().await;
}

/// A head switch is refused while a turn runs: a mid-turn switch would let
/// the running turn persist onto the wrong branch. A running background
/// task refuses it too, recorded or not, as it refuses an environment edit.
#[tokio::test]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: paced streaming on the successful path"
)]
async fn a_head_switch_is_refused_while_work_is_live() {
    async fn assert_env_edit_refused(harness: &Harness, session: &str) {
        let handles = harness.host.local_handles(session).await.unwrap();
        let env_entries = |log: &aj_session::SessionLog| {
            log.all()
                .entries_in_order()
                .iter()
                .filter(|entry| matches!(entry.entry, aj_session::LogEntryKind::EnvChange { .. }))
                .count()
        };
        let before = env_entries(&*handles.log.lock().await);
        assert!(matches!(
            harness
                .host
                .command(
                    session,
                    Command::Env {
                        key: "BUSY_EDIT".into(),
                        value: Some("not installed".into()),
                    }
                )
                .await,
            Err(HostError::Conflict { .. })
        ));
        assert_eq!(env_entries(&*handles.log.lock().await), before);
        assert!(harness.host.environment(session).await.unwrap().is_empty());
    }

    // A slow-streaming turn, so the switch lands mid-turn.
    let harness = Harness::with_provider(scripted(
        vec![finalized_text_message("a fairly long answer to stream")],
        1,
        Duration::from_millis(20),
    ));
    let session = harness.create().await;
    let mut stream = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "hi").await;

    let err = harness
        .host
        .command(
            &session,
            Command::Head {
                changes: Default::default(),
                target: HeadTarget::Entry("whatever".to_string()),
            },
        )
        .await
        .expect_err("a mid-turn head switch is refused");
    assert!(matches!(err, HostError::Conflict { .. }), "got {err:?}");
    assert_env_edit_refused(&harness, &session).await;

    stream.pump_until_idle().await;

    // Now with a live background task instead of a turn.
    let harness = Harness::with_provider(scripted(
        vec![
            calling(
                "backgrounding it",
                "call-bash",
                "bash",
                serde_json::json!({"command": "sleep 30", "run_in_background": true,
                                   "description": "sleep"}),
            ),
            finalized_text_message("started it"),
        ],
        0,
        Duration::ZERO,
    ));
    let session = harness.create().await;
    let mut stream = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "background something").await;
    stream.pump_until_idle().await;
    assert!(
        running_tasks(&harness.host, &session).await > 0,
        "a background task is live",
    );

    // The task is recorded and would outlive a switch, but its notice
    // belongs to this thread, so it holds the head (see
    // `a_head_switch_waits_for_a_branchs_tasks_and_their_notices`).
    let err = harness
        .host
        .command(
            &session,
            Command::Head {
                changes: Default::default(),
                target: HeadTarget::Entry("whatever".to_string()),
            },
        )
        .await
        .expect_err("a running task holds the head");
    assert!(matches!(err, HostError::Conflict { .. }), "got {err:?}");
    assert!(
        running_tasks(&harness.host, &session).await > 0,
        "a refused switch lets go of nothing",
    );
    assert_env_edit_refused(&harness, &session).await;

    harness.host.shutdown().await;
}

/// A head switch to an entry that is not in the log is a 404, and one to a
/// known entry whose role cannot be a head is a malformed request. The
/// underlying log refuses both with one error, so the host tells them apart:
/// a 404 for the first, a 400 for the second.
#[tokio::test]
async fn a_head_switch_to_an_unknown_entry_is_refused() {
    let harness = Harness::new(sub_agent_turn());
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;

    let err = harness
        .host
        .command(
            &session,
            Command::Head {
                changes: Default::default(),
                target: HeadTarget::Entry("no-such-entry".to_string()),
            },
        )
        .await
        .expect_err("unknown entries are refused");
    assert!(matches!(err, HostError::UnknownEntry(_)), "got {err:?}");

    // A sub-agent entry exists but cannot be a head.
    harness.prompt(&session, "delegate it").await;
    client.pump_until_idle().await;
    let sub_entry = {
        let handles = harness
            .host
            .local_handles(&session)
            .await
            .expect("live session");
        let log = handles.log.lock().await;
        log.all()
            .entries_in_order()
            .into_iter()
            .find(|entry| entry.agent_id == Some(1))
            .expect("the sub-agent run wrote entries")
            .id
            .clone()
    };
    let err = harness
        .host
        .command(
            &session,
            Command::Head {
                changes: Default::default(),
                target: HeadTarget::Entry(sub_entry),
            },
        )
        .await
        .expect_err("a sub-agent entry cannot be a head");
    assert!(matches!(err, HostError::Invalid(_)), "got {err:?}");
    harness.host.shutdown().await;
}

/// A `before` target moves the head to the named entry's parent, which is
/// what makes branching from a transcript message replace that message
/// rather than continue after it.
///
/// The resolution is the host's, so an unknown entry is a 404 and an entry
/// with no parent is refused rather than silently branching from nothing.
#[tokio::test]
async fn a_head_switch_before_an_entry_lands_on_its_parent() {
    let harness = Harness::new(vec![
        finalized_text_message("the first answer"),
        finalized_text_message("the second answer"),
    ]);
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "first").await;
    client.pump_until_idle().await;
    harness.prompt(&session, "second").await;
    client.pump_until_idle().await;

    // The second user message, and the entry the head has to land on.
    let (second_user, its_parent, root) = {
        let handles = harness
            .host
            .local_handles(&session)
            .await
            .expect("live session");
        let log = handles.log.lock().await;
        let all = log.all();
        let entries = all.entries_in_order();
        let users: Vec<&aj_session::LogEntry> = entries
            .iter()
            .copied()
            .filter(|entry| {
                matches!(
                    &entry.entry,
                    aj_session::LogEntryKind::Message { message }
                        if matches!(
                            message.as_stored_wire(),
                            Some(aj_models::types::Message::User(_))
                        )
                )
            })
            .collect();
        let second = users.get(1).expect("two user messages");
        let root = entries.first().expect("a first entry").id.clone();
        (
            second.id.clone(),
            second.parent_id.clone().expect("a parent"),
            root,
        )
    };

    assert!(matches!(
        harness
            .host
            .environment_before(&session, "no-such-entry")
            .await,
        Err(HostError::UnknownEntry(_))
    ));
    assert!(matches!(
        harness.host.environment_before(&session, &root).await,
        Err(HostError::Invalid(_))
    ));

    harness
        .host
        .command(
            &session,
            Command::Head {
                changes: Default::default(),
                target: HeadTarget::Before(second_user.clone()),
            },
        )
        .await
        .expect("branching before a user message is accepted");
    let landed = harness
        .host
        .tree(&session)
        .await
        .expect("tree read")
        .head
        .expect("a head");
    assert_eq!(
        landed, its_parent,
        "the head is the message's parent, so the branch replaces it",
    );

    let err = harness
        .host
        .command(
            &session,
            Command::Head {
                changes: Default::default(),
                target: HeadTarget::Before("no-such-entry".to_string()),
            },
        )
        .await
        .expect_err("an unknown entry is refused");
    assert!(matches!(err, HostError::UnknownEntry(_)), "got {err:?}");

    let err = harness
        .host
        .command(
            &session,
            Command::Head {
                changes: Default::default(),
                target: HeadTarget::Before(root),
            },
        )
        .await
        .expect_err("there is nothing before the first entry");
    assert!(matches!(err, HostError::Invalid(_)), "got {err:?}");
    harness.host.shutdown().await;
}

/// Every head refusal quotes the entry the request named. A `before` target
/// moves the head somewhere else, so a refusal that quoted the entry the
/// switch actually rejected would name an id the client never sent, which it
/// cannot act on or even recognize.
#[tokio::test]
async fn a_head_refusal_names_the_entry_the_request_sent() {
    let harness = Harness::new(sub_agent_turn());
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "delegate it").await;
    client.pump_until_idle().await;

    // A sub-agent entry cannot be a head, and its parent is a different
    // entry, so the two ids are distinguishable in the message.
    let (sub_entry, its_parent) = {
        let handles = harness
            .host
            .local_handles(&session)
            .await
            .expect("live session");
        let log = handles.log.lock().await;
        let all = log.all();
        let entries = all.entries_in_order();
        let sub: std::collections::HashSet<&String> = entries
            .iter()
            .filter(|entry| entry.agent_id == Some(1))
            .map(|entry| &entry.id)
            .collect();
        // A sub-agent entry whose parent is also one, so the resolved head
        // is itself off the main thread and the switch refuses. A spawn
        // root's parent is the assistant message that spawned it, which is
        // a legal head, so it would be accepted.
        let entry = entries
            .iter()
            .find(|entry| {
                entry.agent_id == Some(1)
                    && entry.parent_id.as_ref().is_some_and(|id| sub.contains(id))
            })
            .expect("the sub-agent run wrote more than its root");
        (
            entry.id.clone(),
            entry.parent_id.clone().expect("filtered on Some"),
        )
    };
    assert_ne!(sub_entry, its_parent);
    let read_error = harness
        .host
        .environment_before(&session, &sub_entry)
        .await
        .unwrap_err();

    let err = harness
        .host
        .command(
            &session,
            Command::Head {
                changes: Default::default(),
                target: HeadTarget::Before(sub_entry.clone()),
            },
        )
        .await
        .expect_err("a sub-agent entry's parent is not a legal head");
    assert_eq!(read_error.to_string(), err.to_string());
    let HostError::Invalid(message) = &err else {
        panic!("got {err:?}");
    };
    assert!(
        message.contains(&sub_entry),
        "the refusal names what was asked for: {message}",
    );
    assert!(
        !message.contains(&its_parent),
        "the refusal does not name an entry the client never sent: {message}",
    );
    harness.host.shutdown().await;
}

#[tokio::test]
async fn a_head_switch_restores_code_mode_values_not_the_abandoned_live_store() {
    fn script(source: &str) -> Vec<AssistantMessage> {
        let mut call = finalized_text_message("");
        call.stop_reason = StopReason::ToolUse;
        call.content = vec![AssistantContent::ToolCall(ToolCall {
            id: format!("store-{}", rand::random::<u64>()),
            name: "exec".into(),
            is_raw: true,
            arguments: serde_json::json!(source),
        })];
        vec![call, finalized_text_message("done")]
    }

    let mut run = snapshot(scripted(
        script(r#"store("value", "base");"#),
        0,
        Duration::ZERO,
    ));
    let model = Arc::make_mut(&mut run.main.model_info);
    model.id = "gpt-6-astra".into();
    model.api = "openai-responses".into();
    run.main.model_key = (model.provider.clone(), model.id.clone());
    let harness = Harness::with_run_config(run, vec![], None, None);
    harness.config.lock().unwrap().code_mode = true;
    let session = harness.create().await;
    let mut stream = harness
        .host
        .attach(&[AttachRequest {
            session: session.clone(),
            cursor: None,
        }])
        .await
        .unwrap();
    frames_until(&mut stream, "caught_up", |f| {
        matches!(f, Frame::CaughtUp { .. })
    })
    .await;
    harness.prompt(&session, "save base").await;
    settle(&harness, &session, &mut stream).await;
    let handles = harness.host.local_handles(&session).await.unwrap();
    let base = handles.log.lock().await.head().unwrap().clone();
    harness
        .install_script(
            &session,
            script(r#"store("value", "abandoned"); store("sibling_only", true);"#),
        )
        .await;
    harness.prompt(&session, "change values").await;
    settle(&harness, &session, &mut stream).await;
    {
        let log = handles.log.lock().await;
        let store = log
            .all()
            .linearize(log.head().unwrap(), AgentId::Main)
            .code_mode_store();
        assert_eq!(store["value"], "abandoned");
        assert_eq!(store["sibling_only"], true);
    }
    harness
        .host
        .command(
            &session,
            Command::Head {
                changes: Default::default(),
                target: HeadTarget::Entry(base),
            },
        )
        .await
        .unwrap();
    let mut stream = harness
        .host
        .attach(&[AttachRequest {
            session: session.clone(),
            cursor: None,
        }])
        .await
        .unwrap();
    frames_until(&mut stream, "caught_up", |f| {
        matches!(f, Frame::CaughtUp { .. })
    })
    .await;
    harness
        .install_script(
            &session,
            script(r#"text(load("value") + ":" + String(load("sibling_only")));"#),
        )
        .await;
    harness.prompt(&session, "read selected branch").await;
    settle(&harness, &session, &mut stream).await;
    {
        let log = handles.log.lock().await;
        let messages = log
            .all()
            .linearize(log.head().unwrap(), AgentId::Main)
            .messages();
        let result = messages
            .iter()
            .rev()
            .find_map(|message| match message {
                aj_models::types::Message::ToolResult(result) if result.tool_name == "exec" => {
                    Some(result)
                }
                _ => None,
            })
            .unwrap();
        assert!(!result.is_error);
        assert!(
            serde_json::to_string(result)
                .unwrap()
                .contains("base:undefined")
        );
    }
    harness.host.shutdown().await;
}

/// A head switch forgets what belonged to the branch it left: the live
/// agents of its sub-agents are dropped and its background tasks leave the
/// table. A sub-agent the new branch does not show cannot be prompted.
///
/// Without that, a prompt to a sub-agent of the abandoned branch is
/// accepted and grows that branch, published as durable frames under the
/// new epoch, which every attached client folds into the new branch's
/// transcript.
#[tokio::test]
async fn a_head_switch_forgets_the_abandoned_branch() {
    let harness = Harness::new(background_sub_turn());
    let session = harness.create().await;
    let mut stream = harness
        .host
        .attach(&[AttachRequest {
            session: session.clone(),
            cursor: None,
        }])
        .await
        .expect("attach");
    frames_until(&mut stream, "caught_up", |frame| {
        matches!(frame, Frame::CaughtUp { .. })
    })
    .await;
    harness.prompt(&session, "kick it off").await;
    settle(&harness, &session, &mut stream).await;

    let handles = harness
        .host
        .local_handles(&session)
        .await
        .expect("live session");
    assert_eq!(
        handles.registry.ids(),
        vec![1],
        "the background sub-agent is retained and promptable",
    );
    assert!(
        !handles.task_registry.snapshot().is_empty(),
        "and its run is in the task table",
    );
    // The system prompt, which is before the sub-agent was spawned.
    let (head, entries_before) = {
        let log = handles.log.lock().await;
        let head = log.system_prompt_id().cloned().expect("a root");
        (head, log.all().entries_in_order().len())
    };

    harness
        .host
        .command(
            &session,
            Command::Head {
                changes: Default::default(),
                target: HeadTarget::Entry(head),
            },
        )
        .await
        .expect("head switch on an idle session");

    assert!(
        handles.registry.ids().is_empty(),
        "the abandoned branch's live sub-agents are dropped",
    );
    assert!(
        handles.task_registry.snapshot().is_empty(),
        "and its finished tasks left the table",
    );
    let err = harness
        .host
        .command(
            &session,
            Command::Prompt {
                agent: AgentId::Sub(1),
                content: vec![UserContent::text("keep going")],
            },
        )
        .await
        .expect_err("a sub-agent of the abandoned branch cannot be prompted");
    assert!(
        matches!(&err, HostError::Conflict { reason } if reason.contains("no run on this branch")),
        "got {err:?}"
    );
    assert!(handles.registry.ids().is_empty());
    assert_eq!(
        handles.log.lock().await.all().entries_in_order().len(),
        entries_before,
        "and the refused prompt grew no thread",
    );
    harness.host.shutdown().await;
}

// ---------------------------------------------------------------------------
// 6. Session locks
// ---------------------------------------------------------------------------

/// A live session holds its advisory lock, so a second writer is refused
/// until the host tears the session down.
#[tokio::test]
async fn a_live_session_holds_its_lock_until_teardown() {
    let harness = Harness::new(vec![finalized_text_message("on the record")]);
    let session = harness.create().await;
    // Punctuate the log, so the session is discoverable on disk and a
    // second writer's refusal is the lock rather than a missing session.
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "hi").await;
    client.pump_until_idle().await;
    drop(client);

    assert!(
        SessionLock::try_acquire(&harness.persistence, &session, "a-rival-writer")
            .expect("try_acquire")
            .is_none(),
        "the host holds the session's lock while it is live",
    );

    // A second host over the same store cannot materialize it. The stream
    // opens and the session is refused on it, which is where the
    // refusal a user reads now lives.
    let rival = harness.revive(Vec::new());
    let mut stream = rival
        .host
        .attach(&[attach_request(&session)])
        .await
        .expect("the stream opens");
    let refusal = frames_until(&mut stream, "the refusal", |frame| {
        matches!(frame, Frame::Error { .. })
    })
    .await;
    let Some(Frame::Error { code, message, .. }) = refusal.last() else {
        panic!("a locked session cannot be materialized twice: {refusal:?}");
    };
    assert_eq!(code, "locked", "{message}");
    // The refusal names a holder, which is what a user needs to go and quit
    // it. That the holder named is the one holding rather than the one
    // refused cannot be checked here: both hosts run in this process, so
    // they share a pid, and `revive` shares the store, so they resolve the
    // same host id. `a_refused_materialization_leaves_the_log_untouched` is
    // where the two are distinguishable, because there the holder is the
    // test's own lock under a host id no host has.
    assert!(
        message.contains(&format!("pid {}", std::process::id())),
        "the refusal names the process that holds it: {message}",
    );
    assert!(
        message.contains(&harness.host.hello().host_id),
        "and the host id it was taken under: {message}",
    );
    drop(stream);

    harness.host.shutdown().await;
    let reacquired = SessionLock::try_acquire(&harness.persistence, &session, "a-rival-writer")
        .expect("try_acquire")
        .expect("the lock is free once the host tore the session down");
    drop(reacquired);
    rival.host.shutdown().await;
}

/// A materialization the lock refuses must not have touched the log. The
/// build is not read-only: a resume truncates a torn trailing line and the
/// repair walk appends synthesized tool results, so taking the lock after
/// it would let a refused host rewrite the file the real writer owns.
#[tokio::test]
async fn a_refused_materialization_leaves_the_log_untouched() {
    let mut harness = Harness::new(vec![finalized_text_message("on the record")]);
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "hi").await;
    client.pump_until_idle().await;
    drop(client);
    harness.host.shutdown().await;

    // A JSONL session with a torn trailing line, which a resume imports
    // without.
    let path = harness.demote_to_jsonl(&session);
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .expect("reopen the log");
    std::io::Write::write_all(&mut file, b"{\"id\":\"torn\"").expect("append a torn line");
    drop(file);
    let before = std::fs::read(&path).expect("read the log");

    // Another writer holds the session, so every attempt below is refused.
    let held = SessionLock::try_acquire(&harness.persistence, &session, "a-rival-writer")
        .expect("try_acquire")
        .expect("the lock is free once the host tore the session down");

    let rival = harness.revive(Vec::new());
    for what in ["command", "attach"] {
        let refusal = match what {
            "command" => rival
                .host
                .command(&session, prompt("hi"))
                .await
                .expect_err("a locked session cannot be commanded")
                .to_string(),
            // The attach opens its stream and refuses the session on it (spec
            // 6.5), so the refusal to read is the frame's own message.
            _ => {
                let mut stream = rival
                    .host
                    .attach(&[attach_request(&session)])
                    .await
                    .expect("the stream opens");
                let frames = frames_until(&mut stream, "the refusal", |frame| {
                    matches!(frame, Frame::Error { .. })
                })
                .await;
                let Some(Frame::Error { message, .. }) = frames.last() else {
                    panic!("a locked session cannot be attached: {frames:?}");
                };
                message.clone()
            }
        };
        assert!(refusal.contains("is held by pid"), "{what}: {refusal}");
        assert!(refusal.contains("a-rival-writer"), "{what}: {refusal}");
        assert_eq!(
            std::fs::read(&path).expect("read the log"),
            before,
            "the refused {what} rewrote the log",
        );
        assert!(
            !harness.persistence.in_database(&session).unwrap(),
            "the refused {what} imported the session",
        );
    }

    // Once admitted, the open imports the session and tells its client about
    // the record it left out, right after the attach block. The file stays.
    drop(held);
    let mut opened = Client::attach(&rival.host, &session).await;
    let notice = bounded("the recovery notice", opened.stream.recv())
        .await
        .expect("an open stream");
    match &notice {
        Frame::Event { event, .. } => match event.known() {
            Some(AgentEvent::Notice { text, .. }) => assert!(
                text.starts_with("Recovered this session after an interrupted write."),
                "the recovery notice: {text}"
            ),
            other => panic!("expected the recovery notice, got {other:?}"),
        },
        other => panic!("expected the recovery notice frame, got {other:?}"),
    }
    assert!(harness.persistence.in_database(&session).unwrap());
    assert_eq!(std::fs::read(&path).expect("read the log"), before);
    rival.host.shutdown().await;
}

/// Every request after shutdown is refused. The session map is drained and
/// the fan-out closed by then, so serving one would rebuild the session
/// behind a driver nobody will ever tell to stop, and re-take its advisory
/// lock. Reachable from a request in flight when SIGTERM lands.
#[tokio::test]
async fn requests_after_shutdown_are_refused() {
    let harness = Harness::new(vec![finalized_text_message("on the record")]);
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "hi").await;
    client.pump_until_idle().await;
    drop(client);

    harness.host.shutdown().await;

    let refusals: Vec<String> = vec![
        harness
            .host
            .command(&session, prompt("hi"))
            .await
            .expect_err("command")
            .to_string(),
        harness
            .host
            .attach(&[AttachRequest {
                session: session.clone(),
                cursor: None,
            }])
            .await
            .err()
            .expect("attach")
            .to_string(),
        harness.host.create().await.expect_err("create").to_string(),
        harness
            .host
            .sessions()
            .await
            .err()
            .expect("sessions")
            .to_string(),
        harness
            .host
            .task_output(&session, 1, 0)
            .await
            .err()
            .expect("task output")
            .to_string(),
        harness
            .host
            .tree(&session)
            .await
            .err()
            .expect("tree")
            .to_string(),
        harness
            .host
            .local_handles(&session)
            .await
            .err()
            .expect("local handles")
            .to_string(),
    ];
    for refusal in &refusals {
        assert!(refusal.contains("shut down"), "got {refusal}");
    }

    let free = SessionLock::try_acquire(&harness.persistence, &session, "a-rival-writer")
        .expect("try_acquire")
        .expect("no request re-took the session's lock");
    drop(free);
}

// ---------------------------------------------------------------------------
// 6b. Idle release
// ---------------------------------------------------------------------------

/// Short enough that a test can wait one out, long enough that the sweeper's
/// half-grace tick and a scripted turn fit inside it without racing.
const IDLE_GRACE: Duration = Duration::from_millis(200);

/// The summary the host's directory reports for `session`, if it names it.
///
/// Every row the host produces goes through here or through
/// [`directories`], and both check the invariant the wire type documents but
/// does not enforce: a position is present exactly when the row is live (spec
/// 6.8). Checking it on the way past is what makes it hold for every
/// directory any test in this file ever looks at, rather than for the handful
/// a dedicated test would build.
async fn summary(host: &SessionHost, session: &str) -> Option<aj_wire::SessionSummary> {
    let sessions = host.sessions().await.expect("sessions").sessions;
    assert_rows_well_formed(&sessions);
    sessions.into_iter().find(|entry| entry.id == session)
}

/// How many of a live session's background tasks the host's task registry
/// reports as still running.
async fn running_tasks(host: &SessionHost, session: &str) -> usize {
    host.local_handles(session)
        .await
        .expect("live session")
        .task_registry
        .snapshot()
        .iter()
        .filter(|task| task.status == TaskStatus::Running)
        .count()
}

/// Panic unless every row carries a position exactly when it is live.
fn assert_rows_well_formed(sessions: &[aj_wire::SessionSummary]) {
    for row in sessions {
        assert_eq!(
            row.live,
            row.last_seq.is_some(),
            "a position is present iff the row is live: {row:?}",
        );
    }
}

/// Wait until the host reports `session` as no longer live, and answer the
/// summary it reports for it.
async fn until_released(host: &SessionHost, session: &str) -> aj_wire::SessionSummary {
    bounded("the session to be released", async {
        loop {
            let entry = summary(host, session)
                .await
                .expect("a released session is still in the directory");
            if !entry.live {
                return entry;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
}

/// Assert `session` stays live for `windows` grace periods.
async fn stays_live(host: &SessionHost, session: &str, windows: u32) {
    for _ in 0..windows {
        tokio::time::sleep(IDLE_GRACE).await;
        assert!(
            summary(host, session).await.expect("listed").live,
            "the session must still be live",
        );
    }
}

/// An idle session nobody is attached to is released once the grace is up: its
/// driver is gone, its lock is free for another writer, and the directory
/// reports it cold with the stamp its own work left.
#[tokio::test]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: 200ms idle-retention windows"
)]
async fn an_idle_unattached_session_is_released() {
    let harness =
        Harness::with_idle_grace(vec![finalized_text_message("on the record")], IDLE_GRACE);
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "hi").await;
    client.pump_until_idle().await;
    let live = summary(&harness.host, &session).await.expect("listed");
    assert!(
        live.live && live.last_seq.is_some_and(|seq| seq > 0),
        "a live row reports the position the host holds",
    );

    // Attached, so it stays however long it idles.
    stays_live(&harness.host, &session, 2).await;
    drop(client);

    let released = until_released(&harness.host, &session).await;
    assert_eq!(
        released.last_seq, None,
        "a cold row carries no position: producing one would read the log",
    );
    assert!(
        released.last_activity >= live.last_activity,
        "and the liveness flip does not walk the row's stamp backwards, \
         {} is older than {}",
        released.last_activity,
        live.last_activity,
    );
    assert!(!released.working);
    let lock = SessionLock::try_acquire(&harness.persistence, &session, "a-rival-writer")
        .expect("try_acquire")
        .expect("the release freed the session's lock");
    drop(lock);
    harness.host.shutdown().await;
}

/// A live row's stamp moves on durable events and on nothing else.
/// Streaming chunks are lossy and carry no log position, so a turn's stamp
/// steps once per durable entry rather than once per frame, which is also
/// what keeps the `list` publisher's suppression from being defeated by a
/// stamp that ticks on every event.
#[tokio::test]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: paced streaming on the successful path"
)]
async fn a_lossy_event_does_not_move_a_sessions_stamp() {
    let harness = Harness::with_provider(scripted(
        vec![finalized_text_message("a slowly streamed answer")],
        1,
        Duration::from_millis(20),
    ));
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    let idle = summary(&harness.host, &session)
        .await
        .expect("listed")
        .last_activity;

    harness.prompt(&session, "hi").await;
    // The prompt's own entry is durable, so by the first streamed chunk the
    // stamp has already stepped once. Everything from here to the message's
    // end is lossy.
    let chunk = |frame: &Frame| {
        matches!(frame, Frame::Event { event, .. }
            if matches!(event.known(), Some(AgentEvent::MessageUpdate { .. })))
    };
    frames_until(&mut client.stream, "the first streamed chunk", chunk).await;
    let streaming = summary(&harness.host, &session)
        .await
        .expect("listed")
        .last_activity;
    assert!(streaming > idle, "the prompt's own entry moved the stamp");

    for nth in 0..3 {
        frames_until(&mut client.stream, "another streamed chunk", chunk).await;
        assert_eq!(
            summary(&harness.host, &session)
                .await
                .expect("listed")
                .last_activity,
            streaming,
            "chunk {nth} carries no log position, so it moves no stamp",
        );
    }

    client.pump_until_idle().await;
    assert!(
        summary(&harness.host, &session)
            .await
            .expect("listed")
            .last_activity
            > streaming,
        "and the message's durable end does move it",
    );
    harness.host.shutdown().await;
}

/// Materializing a session is not activity. A resume reports the stamp its
/// log bears, so a session the user merely opens does not claim it just did
/// something, and the row survives a round trip through liveness unchanged.
#[tokio::test]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: 200ms idle-retention windows"
)]
async fn a_resumed_session_reports_its_logs_stamp_in_both_directions() {
    let harness =
        Harness::with_idle_grace(vec![finalized_text_message("on the record")], IDLE_GRACE);
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "hi").await;
    client.pump_until_idle().await;
    drop(client);
    harness.host.shutdown().await;

    let modified = harness
        .persistence
        .session_metadata(&session)
        .expect("read the store")
        .expect("the stored session")
        .modified_at;

    let revived = harness.revive_with_idle_grace(Vec::new(), Some(IDLE_GRACE));
    let client = Client::attach(&revived.host, &session).await;
    let live = summary(&revived.host, &session).await.expect("listed");
    assert!(live.live);
    // Exact, not a bound: a fresh host holds no row for the session, so the
    // store is the only answer there is. It stays exact through the release
    // below because a clean resume and a release write nothing, so the
    // stored stamp does not move.
    assert_eq!(
        live.last_activity, modified,
        "a resume reports what the log says, not the moment it was opened",
    );

    drop(client);
    let released = until_released(&revived.host, &session).await;
    assert_eq!(
        released.last_activity, modified,
        "and going cold again leaves it exactly where it was",
    );
    revived.host.shutdown().await;
}

/// A session's activity stamp never walks backwards, in either direction over
/// the liveness flip. The two sides read different clocks that
/// straddle the write: a live row reports when the driver saw the append, a
/// cold one what the file says, and the driver's is the later of the two by
/// however long the event took to reach it. A client stores the stamp it saw
/// at view time, so a row that goes back in time is a glyph that will not
/// fire for output the user has not seen.
#[tokio::test]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: 200ms idle-retention windows"
)]
async fn a_sessions_stamp_survives_a_round_trip_through_liveness() {
    let harness = Harness::with_idle_grace(
        vec![
            finalized_text_message("on the record"),
            finalized_text_message("and again"),
        ],
        IDLE_GRACE,
    );
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "hi").await;
    client.pump_until_idle().await;
    let live = summary(&harness.host, &session)
        .await
        .expect("listed")
        .last_activity;
    drop(client);

    let released = until_released(&harness.host, &session).await;
    assert!(
        released.last_activity >= live,
        "going cold walked the row back: {} < {live}",
        released.last_activity,
    );

    // And back again, in the same host, so the row the release recorded is
    // still in the cold cache for the materialization to start from.
    let mut client = Client::attach(&harness.host, &session).await;
    let relived = summary(&harness.host, &session).await.expect("listed");
    assert!(relived.live);
    assert!(
        relived.last_seq.is_some_and(|seq| seq > 0),
        "and going live hands the row a position again: {relived:?}",
    );
    assert!(
        relived.last_activity >= released.last_activity,
        "coming back live walked the row back: {} < {}",
        relived.last_activity,
        released.last_activity,
    );

    // A second turn moves it forward, from the stamp it kept rather than from
    // whatever the file happened to say.
    harness.prompt(&session, "more").await;
    client.pump_until_idle().await;
    assert!(
        summary(&harness.host, &session)
            .await
            .expect("listed")
            .last_activity
            > relived.last_activity,
        "and durable work still moves it",
    );
    drop(client);
    harness.host.shutdown().await;
}

/// A client that stays attached keeps its session live: attachment is the
/// retention signal, so a sidebar-era client that holds
/// background sessions holds their locks, deliberately.
#[tokio::test]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: 200ms idle-retention windows"
)]
async fn an_attached_session_is_never_released() {
    let harness = Harness::with_idle_grace(vec![finalized_text_message("hi back")], IDLE_GRACE);
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "hi").await;
    client.pump_until_idle().await;

    stays_live(&harness.host, &session, 5).await;
    assert!(
        SessionLock::try_acquire(&harness.persistence, &session, "a-rival-writer")
            .expect("try_acquire")
            .is_none(),
        "and it still holds the session's lock",
    );
    drop(client);
    until_released(&harness.host, &session).await;
    harness.host.shutdown().await;
}

/// Work outlasting its client holds a session live, and so does a queued
/// message: the queues are memory only, so releasing a session with one
/// pending would discard it. Both let go once they are gone.
#[tokio::test]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: 200ms idle-retention windows"
)]
async fn live_work_and_queued_messages_hold_a_session_live() {
    let harness = Harness::with_idle_grace(vec![finalized_text_message("noted")], IDLE_GRACE);
    let session = harness.create().await;
    // Punctuate the log first: a session with nothing on disk is never
    // released, so this test would pass for the wrong reason.
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "hi").await;
    client.pump_until_idle().await;
    let handles = harness.host.local_handles(&session).await.expect("handles");
    let (task, _cancel) = handles.task_registry.register_unowned_for_test(
        AgentId::Main,
        "call-1".into(),
        TaskKind::Bash {
            command: "sleep 100".into(),
        },
        "sleep 100".into(),
        Arc::new(FixedTaskOutput),
    );
    // Nobody is attached from here on: the task is the only thing holding it.
    drop(client);
    stays_live(&harness.host, &session, 2).await;

    // Queued before the task is finished, so no tick can find the session with
    // neither of the two holding it.
    queue_follow_up(&handles.journal, AgentId::Main, "later").await;
    handles
        .task_registry
        .set_status(task, TaskStatus::Exited(Some(0)));
    stays_live(&harness.host, &session, 2).await;

    harness
        .host
        .command(&session, Command::Queue(QueueOp::Clear))
        .await
        .expect("clearing the queue");
    until_released(&harness.host, &session).await;
    harness.host.shutdown().await;
}

/// The grace runs from the last client detaching, not only from the session's
/// own last durable work. A session idle for hours with a client attached must
/// not go the instant that client lets go: the next attach would re-resume the
/// whole log for nothing, which is what the grace exists to prevent.
#[tokio::test]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: 200ms idle-retention windows"
)]
async fn a_detach_starts_the_grace_over() {
    let harness = Harness::with_idle_grace(vec![finalized_text_message("recorded")], IDLE_GRACE);
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "hi").await;
    client.pump_until_idle().await;
    // Attached and idle for several graces, so the session's own work clock is
    // stale long before the client lets go.
    stays_live(&harness.host, &session, 3).await;
    drop(client);

    // Half a grace after the detach: the release may not have happened yet.
    tokio::time::sleep(IDLE_GRACE / 2).await;
    assert!(
        summary(&harness.host, &session).await.expect("listed").live,
        "the grace must run from the detach, not from the last durable work",
    );
    until_released(&harness.host, &session).await;
    harness.host.shutdown().await;
}

/// A release publishes the directory. The liveness flag flipping is the whole
/// wire surface of a release, and a client watching another
/// session has no other way to learn it: a released session emits no events.
#[tokio::test]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: 200ms idle-retention windows"
)]
async fn a_release_publishes_the_directory() {
    let harness = Harness::with_idle_grace(
        vec![
            finalized_text_message("on the record"),
            finalized_text_message("watching"),
        ],
        IDLE_GRACE,
    );
    let going = harness.create().await;
    let mut client = Client::attach(&harness.host, &going).await;
    harness.prompt(&going, "hi").await;
    client.pump_until_idle().await;

    // A second session carries the stream that has to learn about the first. It
    // stays attached, so it is never released itself.
    let watching = harness.create().await;
    let mut stream = harness
        .host
        .attach(&[AttachRequest {
            session: watching.clone(),
            cursor: None,
        }])
        .await
        .expect("attach");
    frames_until(&mut stream, "caught_up", |frame| {
        matches!(frame, Frame::CaughtUp { .. })
    })
    .await;
    // Quiesce the directory, so the frame asserted on below can only have come
    // from the release.
    loop {
        tokio::time::sleep(LIST_SETTLE).await;
        if drained(&mut stream)
            .iter()
            .all(|frame| !matches!(frame, Frame::List { .. }))
        {
            break;
        }
    }
    // Nothing holds `going` from here on.
    drop(client);

    frames_until(
        &mut stream,
        "the directory to report the release",
        |frame| {
            matches!(frame, Frame::List { sessions, .. }
            if sessions.iter().any(|entry| entry.id == going && !entry.live))
        },
    )
    .await;
    drop(stream);
    harness.host.shutdown().await;
}

/// The grace starts over from the session's own work, not from whenever the
/// sweeper last happened to look. A sweeper that only sampled its own
/// observations would release a session the instant a tick came due, however
/// recently the session had been working, which is the resume thrash the grace
/// exists to prevent.
#[tokio::test]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: 200ms idle-retention windows"
)]
async fn work_between_two_ticks_restarts_the_grace() {
    let harness = Harness::with_idle_grace(
        vec![
            finalized_text_message("punctuation"),
            finalized_text_message("and a second answer"),
        ],
        IDLE_GRACE,
    );
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "punctuate").await;
    client.pump_until_idle().await;
    drop(client);

    // Long enough for the sweeper to have stamped this session as idle, short
    // enough that it is not due yet.
    tokio::time::sleep(IDLE_GRACE * 3 / 4).await;
    assert!(
        summary(&harness.host, &session).await.expect("listed").live,
        "the session is not due yet, so the work below lands between two ticks",
    );

    harness.prompt(&session, "one more thing").await;
    bounded("the second turn to finish", async {
        while summary(&harness.host, &session)
            .await
            .is_some_and(|entry| entry.working)
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;

    // Less than a grace after the work, so the session must still be here.
    tokio::time::sleep(IDLE_GRACE * 3 / 4).await;
    assert!(
        summary(&harness.host, &session).await.expect("listed").live,
        "released inside its own grace, measured from the last work",
    );
    until_released(&harness.host, &session).await;
    harness.host.shutdown().await;
}

/// An undelivered task-task notification holds a session live. The notice queue
/// is memory only, like the message queues, so a release would discard a
/// completion the model never saw.
#[tokio::test]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: 200ms idle-retention windows"
)]
async fn an_undelivered_task_notice_holds_a_session_live() {
    let harness = Harness::with_idle_grace(
        vec![
            finalized_text_message("punctuation"),
            finalized_text_message("noted, thanks"),
        ],
        IDLE_GRACE,
    );
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "punctuate").await;
    client.pump_until_idle().await;
    let handles = harness.host.local_handles(&session).await.expect("handles");
    let (task, _cancel) = handles.task_registry.register_unowned_for_test(
        AgentId::Main,
        "call-1".into(),
        TaskKind::Bash {
            command: "true".into(),
        },
        "true".into(),
        Arc::new(FixedTaskOutput),
    );
    // Finished, but its notice is still queued for an agent that has not run
    // since. Nothing is attached from here on.
    handles
        .task_registry
        .finish(
            task,
            TaskStatus::Exited(Some(0)),
            aj_agent::tool::TaskNotice {
                owner: AgentId::Main,
                task_id: task,
                kind: TaskKind::Bash {
                    command: "true".into(),
                },
                label: "true".into(),
                status: TaskStatus::Exited(Some(0)),
                body: "exit 0".into(),
            },
        )
        .expect("an unrecorded task's end is not refused");
    drop(client);
    stays_live(&harness.host, &session, 2).await;
    assert_eq!(
        running_tasks(&harness.host, &session).await,
        0,
        "the task itself is finished: the queued notice is what holds it",
    );

    // A turn drains the notice into the model, and the session can go.
    harness.prompt(&session, "anything for me?").await;
    until_released(&harness.host, &session).await;
    harness.host.shutdown().await;
}

/// A released session's activity stamp never goes backwards. The stamp is
/// what a client derives unseen output from, so a release
/// publishing a row that predates the session's own work would silently erase
/// it.
#[tokio::test]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: 200ms idle-retention windows"
)]
async fn a_release_never_lowers_the_stamp_it_publishes() {
    let harness = Harness::with_idle_grace(
        vec![
            finalized_text_message("first"),
            finalized_text_message("second"),
        ],
        IDLE_GRACE,
    );
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "punctuate").await;
    client.pump_until_idle().await;
    // Where the row stood before the work below.
    let before = summary(&harness.host, &session)
        .await
        .expect("listed")
        .last_activity;
    harness.prompt(&session, "more").await;
    client.pump_until_idle().await;
    let live = summary(&harness.host, &session)
        .await
        .expect("listed")
        .last_activity;
    assert!(live > before, "the second turn moved the session's stamp");
    drop(client);

    let released = until_released(&harness.host, &session).await;
    assert!(
        released.last_activity >= live,
        "the release published the stamp the session actually reached, \
         {} is older than {live}",
        released.last_activity,
    );
    harness.host.shutdown().await;
}

/// A client re-attaching after a release is served a fresh epoch and a full
/// backfill, and folds to the same state as one that never lost the session.
/// The epoch dies with the materialization, so the cursor the
/// client still holds names a history this host no longer has.
#[tokio::test]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: 200ms idle-retention windows"
)]
async fn attaching_after_a_release_rebuilds_the_same_state() {
    let harness =
        Harness::with_idle_grace(vec![finalized_text_message("recorded answer")], IDLE_GRACE);
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "hi").await;
    client.pump_until_idle().await;
    let before = client.canonical();
    let cursor = client.client.cursor().expect("a committed cursor");
    drop(client);

    until_released(&harness.host, &session).await;

    // Offering the dead epoch's cursor: the host must not serve it as a
    // suffix, since the session it named is gone.
    let mut rejoined = Client::attach(&harness.host, &session).await;
    let block = rejoined.reattach(&harness.host, cursor.clone()).await;
    let epoch = epoch_of(&block);
    assert_ne!(
        epoch, cursor.epoch,
        "a re-materialization mints a fresh epoch",
    );
    assert!(
        block
            .iter()
            .any(|frame| matches!(frame, Frame::Entries { start: Some(_), .. })),
        "and the block starts afresh rather than after the cursor",
    );
    assert_canonical_eq(
        &rejoined.canonical(),
        &before,
        "a re-attach after a release rebuilds the state the release ended on",
    );
    drop(rejoined);
    harness.host.shutdown().await;
}

/// A command racing the release of its own session is neither lost nor applied
/// twice: it either reaches the driver first, and the driver then declines to
/// go, or it waits out the teardown and re-materializes.
///
/// The commands are spaced across the sweeper's tick, so both branches are
/// actually taken: the test asserts that at least one of them found the session
/// already cold, which is the re-materializing half. A grace of nothing means
/// the sweeper takes every session it finds idle.
#[tokio::test]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: commands paced across real release ticks"
)]
async fn a_command_racing_a_release_is_neither_lost_nor_doubled() {
    let harness = Harness::with_idle_grace(
        vec![
            finalized_text_message("on the record"),
            finalized_text_message("the one and only answer"),
        ],
        Duration::ZERO,
    );
    let session = harness.create().await;
    // Punctuate first: a session with no log on disk is never released, so the
    // race below would not happen at all.
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "hi").await;
    client.pump_until_idle().await;
    drop(client);

    let mut cold_when_issued = 0;
    for _ in 0..20 {
        // Long enough for the sweeper's tick to land in between, so the
        // commands straddle releases rather than all fitting inside one tick.
        tokio::time::sleep(Duration::from_millis(5)).await;
        let cold = summary(&harness.host, &session)
            .await
            .is_some_and(|entry| !entry.live);
        match harness
            .host
            .command(&session, Command::Queue(QueueOp::Clear))
            .await
        {
            Ok(_) => cold_when_issued += usize::from(cold),
            Err(err) => panic!("a command racing a release must not be lost: {err}"),
        }
    }
    assert!(
        cold_when_issued > 0,
        "no command found the session released, so the re-materializing half of \
         the race never ran",
    );

    // And a prompt issued into the same race runs exactly once: the script holds
    // one reply and panics if a second inference asks for one, and the turn is
    // what holds the session live while it runs.
    harness.prompt(&session, "hi again").await;
    until_released(&harness.host, &session).await;
    let client = Client::attach(&harness.host, &session).await;
    assert_eq!(
        assistant_rows(&client.chat, AgentId::Main)
            .iter()
            .filter(|text| *text == "the one and only answer")
            .count(),
        1,
        "the prompt ran once, not once per materialization",
    );
    drop(client);
    harness.host.shutdown().await;
}

/// A session with no log on disk is never released. Release hands a session
/// back to the store, and the store does not know a session it has no file
/// for, so releasing one would drop it: a client that created a session and
/// has not prompted or attached yet would find its id gone.
#[tokio::test]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: 200ms idle-retention windows"
)]
async fn a_session_with_nothing_on_disk_is_never_released() {
    let harness = Harness::with_idle_grace(vec![finalized_text_message("first words")], IDLE_GRACE);
    let session = harness.create().await;
    // Nothing is attached and nothing is queued: only the empty log holds it.
    stays_live(&harness.host, &session, 4).await;
    assert!(
        harness
            .persistence
            .session_metadata(&session)
            .unwrap()
            .is_none(),
        "the log is still unwritten, which is the state under test",
    );

    // And it is still the session the creator was handed: the first prompt
    // lands on it rather than on an unknown id.
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "hi").await;
    let frames = client.pump_until_idle().await;
    assert_eq!(assistant_text(&frames), "first words");
    drop(client);
    // Punctuated now, so the grace applies from here on.
    until_released(&harness.host, &session).await;
    harness.host.shutdown().await;
}

/// A turn with nobody watching is not interrupted by the grace: a client that
/// submits a prompt and closes its stream still gets its work done, and the
/// release waits for the turn rather than cancelling it.
#[tokio::test]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: paced streaming on the successful path"
)]
async fn a_turn_nobody_is_attached_to_is_not_released_out_from_under() {
    let harness = Harness::with_run_config(
        snapshot(scripted(
            vec![
                finalized_text_message("punctuation"),
                finalized_text_message("a slowly streamed answer nobody is watching"),
            ],
            1,
            Duration::from_millis(10),
        )),
        Vec::new(),
        Some(Duration::from_millis(30)),
        None,
    );
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "punctuate").await;
    client.pump_until_idle().await;
    drop(client);

    // Unattached from here on. The turn streams for far longer than the grace.
    harness.prompt(&session, "and now the long one").await;
    let released = until_released(&harness.host, &session).await;

    // The whole answer is on disk: a release that cancelled the turn would have
    // left the transcript short.
    let mut rejoined = Client::attach(&harness.host, &session).await;
    assert!(
        assistant_rows(&rejoined.chat, AgentId::Main)
            .iter()
            .any(|text| text == "a slowly streamed answer nobody is watching"),
        "the turn ran to completion: {:?}",
        assistant_rows(&rejoined.chat, AgentId::Main),
    );
    assert!(
        !rejoined
            .drain_into_fold()
            .iter()
            .any(|frame| matches!(frame, Frame::Event { event, .. }
                if matches!(event.known(), Some(AgentEvent::Notice { text, .. })
                    if text.contains("cancelled")))),
        "and it was not cancelled on the way out",
    );
    assert_eq!(
        released.last_seq, None,
        "and its cold row carries no position"
    );
    drop(rejoined);
    harness.host.shutdown().await;
}

/// A sub-agent's continuation holds the session live too. Only its turn
/// state entries it: main is idle throughout, and a continuation is a turn
/// the host drives rather than a background task, so nothing else names it.
#[tokio::test]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: paced streaming on the successful path"
)]
async fn a_sub_agents_continuation_holds_its_session_live() {
    let mut script = sub_agent_turn();
    // A continuation slow enough to outlast several graces.
    script.push(finalized_text_message(
        "the sub-agent taking its time over a continuation",
    ));
    let harness = Harness::with_run_config(
        snapshot(scripted(script, 1, Duration::from_millis(20))),
        Vec::new(),
        Some(Duration::from_millis(30)),
        None,
    );
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "delegate it").await;
    client.pump_until_idle().await;
    drop(client);

    harness
        .host
        .command(
            &session,
            Command::Prompt {
                agent: AgentId::Sub(1),
                content: vec![UserContent::text("keep going")],
            },
        )
        .await
        .expect("the retained sub-agent runs a continuation");
    // Nobody is attached and main is idle: the sub's turn is the only thing
    // holding the session, and the grace is up several times over before the
    // continuation ends.
    assert!(
        summary(&harness.host, &session).await.expect("listed").live,
        "the session is held while its sub-agent works",
    );
    until_released(&harness.host, &session).await;

    // The continuation ran to the end. A release that took the session while
    // its sub-agent was working would have cancelled the turn mid-answer.
    let rejoined = Client::attach(&harness.host, &session).await;
    assert!(
        assistant_rows(&rejoined.chat, AgentId::Sub(1))
            .iter()
            .any(|text| text == "the sub-agent taking its time over a continuation"),
        "the sub's continuation is in its transcript: {:?}",
        assistant_rows(&rejoined.chat, AgentId::Sub(1)),
    );
    drop(rejoined);
    harness.host.shutdown().await;
}

/// The lock a release frees is a lock another writer can take: a second host
/// over the same store materializes the released session and agrees on its
/// mark.
#[tokio::test]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: 200ms idle-retention windows"
)]
async fn a_released_session_can_be_taken_over_by_another_host() {
    let harness = Harness::with_idle_grace(vec![finalized_text_message("recorded")], IDLE_GRACE);
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "hi").await;
    client.pump_until_idle().await;
    // A settings entry with no message behind it is part of the mark.
    harness
        .host
        .command(
            &session,
            Command::Settings(SettingsChange {
                agent: AgentId::Main,
                persist: PersistAction::None,
                axis: SettingsAxis::Verbosity(Some(aj_conf::ConfigVerbosity::Low)),
            }),
        )
        .await
        .expect("a settings change");
    client.pump_until_idle().await;
    // What the first host's log holds, settings entry included.
    let logged = {
        let handles = harness.host.local_handles(&session).await.expect("handles");
        handles.log.lock().await.last_seq()
    };
    drop(client);

    let released = until_released(&harness.host, &session).await;
    assert_eq!(released.last_seq, None, "and a cold one does not");

    let rival = harness.revive_with_idle_grace(Vec::new(), Some(IDLE_GRACE));
    let taken = Client::attach(&rival.host, &session).await;
    let resumed = summary(&rival.host, &session).await.expect("listed");
    assert!(
        resumed.live,
        "the second host materialized the session the first one let go",
    );
    assert_eq!(
        resumed.last_seq,
        Some(logged),
        "and counted every record the first host wrote, the settings record included",
    );
    assert!(
        assistant_rows(&taken.chat, AgentId::Main)
            .iter()
            .any(|text| text == "recorded"),
        "and its backfill carries the first host's turn",
    );
    drop(taken);
    rival.host.shutdown().await;
    harness.host.shutdown().await;
}

/// A release never drops a session out of the directory, not even for the one
/// refresh that races it. The refresh reads the live set, scans the store with
/// the live logs excluded, then reads the live set again, so a session released
/// in between is in neither half and has to be recovered from the cold cache.
///
/// Opportunistic: it asserts the invariant on every refresh it manages to run
/// across the release, and a run that never lands inside the window still
/// passes. A store with many logs widens the scan, which is what makes landing
/// there likely.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: 200ms idle-retention windows"
)]
async fn a_release_never_drops_a_session_out_of_the_directory() {
    let harness = Harness::with_idle_grace(vec![finalized_text_message("recorded")], IDLE_GRACE);
    let sessions_dir = harness.persistence.sessions_dir().to_path_buf();
    std::fs::create_dir_all(&sessions_dir).expect("sessions dir");
    let entry = serde_json::json!({
        "id": "00000000",
        "timestamp": "2024-01-01T00:00:00Z",
        "thread": "meta",
        "type": "system_prompt",
        "text": "x",
    });
    for i in 0..200 {
        std::fs::write(
            sessions_dir.join(format!("2020-01-01-00-00-00-{i:03}.jsonl")),
            format!("{entry}\n"),
        )
        .expect("write a cold log");
    }

    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "hi").await;
    client.pump_until_idle().await;
    drop(client);

    bounded("the release to happen", async {
        loop {
            let entry = harness
                .host
                .sessions()
                .await
                .expect("sessions")
                .sessions
                .into_iter()
                .find(|entry| entry.id == session);
            match entry {
                Some(entry) if !entry.live => return,
                Some(_) => {}
                None => panic!("the session vanished from the directory across its release"),
            }
        }
    })
    .await;
    harness.host.shutdown().await;
}

/// A release hands the session's row to the directory from the driver's own
/// state, and the next enumeration preserves that answer while the file stays
/// unchanged.
#[tokio::test]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: 200ms idle-retention windows"
)]
async fn a_release_hands_its_row_to_the_directory() {
    let harness = Harness::with_idle_grace(vec![finalized_text_message("recorded")], IDLE_GRACE);
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "hi").await;
    client.pump_until_idle().await;
    // A settings entry after the last message, so the fingerprint the
    // release records has to include it to match what the next enumeration
    // reads.
    harness
        .host
        .command(
            &session,
            Command::Settings(SettingsChange {
                agent: AgentId::Main,
                persist: PersistAction::None,
                axis: SettingsAxis::Thinking(Some(aj_models::ThinkingConfig::High)),
            }),
        )
        .await
        .expect("thinking change");
    let live = summary(&harness.host, &session)
        .await
        .expect("listed")
        .last_activity;

    // A second session carries the stream the release is watched on. A listing
    // would be an enumeration point and obscure whether the release itself
    // published the row.
    let watching = harness.create().await;
    let mut stream = harness
        .host
        .attach(&[AttachRequest {
            session: watching.clone(),
            cursor: None,
        }])
        .await
        .expect("attach");
    frames_until(&mut stream, "caught_up", |frame| {
        matches!(frame, Frame::CaughtUp { .. })
    })
    .await;
    drop(client);
    let frames = frames_until(&mut stream, "the release to be published", |frame| {
        matches!(frame, Frame::List { sessions, .. }
            if sessions.iter().any(|entry| entry.id == session && !entry.live))
    })
    .await;
    let released = directories(&frames)
        .pop()
        .expect("the frame that reported the release")
        .into_iter()
        .find(|entry| entry.id == session)
        .expect("the released session's row");
    assert_eq!(released.last_seq, None, "a cold row carries no position");
    assert!(
        released.last_activity >= live,
        "and the stamp it does carry did not go backwards over the release, \
         {} is older than {live}",
        released.last_activity,
    );

    let still = summary(&harness.host, &session)
        .await
        .expect("the session is still listed");
    assert_eq!(
        still.last_activity, released.last_activity,
        "the row came from what the release recorded, not from the log",
    );
    drop(stream);
    harness.host.shutdown().await;
}

// ---------------------------------------------------------------------------
// 7. Queue mutations emit QueueUpdate
// ---------------------------------------------------------------------------

/// Every queue mutation publishes a `QueueUpdate`, on the enqueue side as
/// well as the drain side, and a second attached subscriber sees them.
#[tokio::test]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: paced streaming on the successful path"
)]
async fn queue_mutations_reach_every_subscriber() {
    let harness = Harness::with_provider(scripted(
        vec![finalized_text_message("a slowly streamed answer")],
        1,
        Duration::from_millis(20),
    ));
    let session = harness.create().await;
    let mut one = Client::attach(&harness.host, &session).await;
    let mut two = Client::attach(&harness.host, &session).await;

    harness.prompt(&session, "hi").await;
    // Busy now, so these queue rather than run.
    harness.prompt(&session, "a follow-up").await;
    harness
        .host
        .command(
            &session,
            Command::Steer {
                agent: AgentId::Main,
                text: "steer me".to_string(),
            },
        )
        .await
        .expect("steer while busy queues");
    harness
        .host
        .command(
            &session,
            Command::Steer {
                agent: AgentId::Main,
                text: String::new(),
            },
        )
        .await
        .expect("an empty steer promotes");
    let withdrawn = harness
        .host
        .command(
            &session,
            Command::Queue(QueueOp::Remove {
                agent: AgentId::Main,
            }),
        )
        .await
        .expect("remove");
    assert!(
        matches!(&withdrawn, CommandOutcome::Withdrawn(Some(text)) if text.contains("steer me")),
        "the withdrawn text comes back so a client can restore it: {withdrawn:?}",
    );
    harness.prompt(&session, "and another").await;
    harness
        .host
        .command(&session, Command::Queue(QueueOp::Clear))
        .await
        .expect("clear");

    // The pending counts each subscriber was told about, in order. Ending
    // empty is no evidence on its own: a client the fan-out handed nothing
    // ends empty too, which is exactly what a broken fan-out looks like.
    let mut seen = Vec::new();
    for (label, client) in [("first", &mut one), ("second", &mut two)] {
        let counts: Vec<(usize, usize)> = client
            .pump_until_idle()
            .await
            .iter()
            .filter_map(queue_counts)
            .collect();
        assert!(
            counts.iter().any(|&(steering, _)| steering > 0),
            "the {label} client never saw the steering message queue up: {counts:?}",
        );
        assert!(
            counts.iter().any(|&(_, follow_up)| follow_up > 0),
            "the {label} client never saw a follow-up queue up: {counts:?}",
        );
        assert!(
            client
                .chat
                .queue()
                .queues
                .iter()
                .all(|queue| queue.steering.is_empty() && queue.follow_up.is_empty()),
            "the {label} client's queue view ends empty: {:?}",
            client.chat.queue(),
        );
        seen.push(counts);
    }
    assert_eq!(
        seen[0], seen[1],
        "both subscribers were told the same sequence of queue states",
    );
    harness.host.shutdown().await;
}

/// A steer with text queues as **steering**, an empty steer promotes the
/// pending follow-up into the steering slot, and both are visible on the
/// stream.
///
/// The two slots decide when the agent delivers a message: steering is
/// injected mid-turn, a follow-up waits for the turn to end. A client reads
/// them off the `QueueUpdate` payloads, so this asserts on the fold of those
/// frames rather than on the queues behind the host.
#[tokio::test]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: paced streaming on the successful path"
)]
async fn a_steer_queues_as_steering_and_an_empty_steer_promotes() {
    let harness = Harness::with_provider(scripted(
        vec![finalized_text_message(
            "an answer streamed slowly enough to queue behind",
        )],
        1,
        Duration::from_millis(30),
    ));
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "hi").await;

    // Busy now, so a prompt queues as a follow-up.
    harness.prompt(&session, "afterwards").await;
    client.drain_into_fold();
    assert_eq!(
        queued(&client, AgentId::Main),
        (Vec::new(), vec!["afterwards".to_string()]),
        "a prompt to a busy agent waits for the turn to end",
    );

    harness
        .host
        .command(
            &session,
            Command::Steer {
                agent: AgentId::Main,
                text: "steer me".to_string(),
            },
        )
        .await
        .expect("steer while busy queues");
    client.drain_into_fold();
    assert_eq!(
        queued(&client, AgentId::Main),
        (vec!["afterwards\nsteer me".to_string()], Vec::new()),
        "a steer with text moves the pending message into the steering slot",
    );

    // Back to a follow-up, so the empty steer below has something to
    // promote.
    harness
        .host
        .command(
            &session,
            Command::Queue(QueueOp::Remove {
                agent: AgentId::Main,
            }),
        )
        .await
        .expect("withdraw");
    harness.prompt(&session, "later then").await;
    client.drain_into_fold();
    assert_eq!(
        queued(&client, AgentId::Main),
        (Vec::new(), vec!["later then".to_string()]),
    );

    harness
        .host
        .command(
            &session,
            Command::Steer {
                agent: AgentId::Main,
                text: String::new(),
            },
        )
        .await
        .expect("an empty steer promotes");
    client.drain_into_fold();
    assert_eq!(
        queued(&client, AgentId::Main),
        (vec!["later then".to_string()], Vec::new()),
        "an empty steer promotes the pending follow-up rather than dropping it",
    );

    harness
        .host
        .command(&session, Command::Queue(QueueOp::Clear))
        .await
        .expect("clear");
    client.pump_until_idle().await;
    harness.host.shutdown().await;
}

/// The `(steering, follow_up)` texts `agent`'s queue holds, as the client
/// folded them out of the `QueueUpdate` frames.
fn queued(client: &Client, agent: AgentId) -> (Vec<String>, Vec<String>) {
    let texts = |messages: &[aj_agent::message::AgentMessage]| {
        messages
            .iter()
            .map(|message| match message.to_projected_wire() {
                Some(aj_models::types::Message::User(user)) => user
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        UserContent::Text(text) => Some(text.text.clone()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join(""),
                other => panic!("a queued message is a user message, got {other:?}"),
            })
            .collect()
    };
    client
        .chat
        .queue()
        .queues
        .iter()
        .find(|queue| queue.agent_id == agent)
        .map(|queue| (texts(&queue.steering), texts(&queue.follow_up)))
        .unwrap_or_default()
}

/// The enqueue side publishes a `QueueUpdate` at every step behind a running
/// turn, which is what a second client's queue view is built from. The
/// prompt that started the turn is never queued, so nothing announces it.
#[tokio::test]
async fn every_queue_mutation_publishes_an_update() {
    let harness = Harness::with_provider(scripted(
        vec![finalized_text_message("a slowly streamed answer")],
        1,
        Duration::from_millis(20),
    ));
    let session = harness.create().await;
    let mut stream = harness
        .host
        .attach(&[AttachRequest {
            session: session.clone(),
            cursor: None,
        }])
        .await
        .expect("attach");
    frames_until(&mut stream, "caught_up", |frame| {
        matches!(frame, Frame::CaughtUp { .. })
    })
    .await;

    harness.prompt(&session, "hi").await;
    let started = frames_until(&mut stream, "the turn to store its prompt", |frame| {
        !stored(frame).is_empty()
    })
    .await;
    let announced = events(&started)
        .iter()
        .filter(|event| matches!(event, AgentEvent::QueueUpdate { .. }))
        .count();
    assert_eq!(announced, 0, "the prompt was never queued");
    let mut updates = 0;
    for command in [
        prompt("a follow-up"),
        Command::Steer {
            agent: AgentId::Main,
            text: "steer me".to_string(),
        },
        Command::Steer {
            agent: AgentId::Main,
            text: String::new(),
        },
        Command::Queue(QueueOp::Remove {
            agent: AgentId::Main,
        }),
        prompt("and another"),
        Command::Queue(QueueOp::Clear),
    ] {
        harness
            .host
            .command(&session, command)
            .await
            .expect("queue mutation");
        // The mutation's own update is queued before the command returns.
        updates += events(&drained(&mut stream))
            .iter()
            .filter(|event| matches!(event, AgentEvent::QueueUpdate { .. }))
            .count();
    }
    assert_eq!(updates, 6, "one update per mutation");
    harness.host.shutdown().await;
}

/// `clear` is session-wide, and every agent it emptied gets its
/// own `QueueUpdate`: a client tracks the queues per agent and would keep
/// showing the ones it was not told about.
///
/// Both agents are made busy first, through commands, because that is the
/// only way the command surface can reach a queued message at all: an idle
/// agent runs a prompt instead of queueing it. The queues a joiner's
/// `caught_up` carries are asserted here for the same reason, against state
/// the host itself built.
#[tokio::test]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: paced streaming on the successful path"
)]
async fn clearing_the_queue_empties_every_agent() {
    let mut script = sub_agent_turn();
    // Two slow turns for the two agents to be busy in, long enough that the
    // prompts below queue behind them rather than starting turns of their own.
    script.push(finalized_text_message(
        "the sub-agent taking its time over a continuation",
    ));
    script.push(finalized_text_message(
        "and the main agent taking its time too",
    ));
    let harness = Harness::with_provider(scripted(script, 1, Duration::from_millis(20)));
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "delegate it").await;
    client.pump_until_idle().await;

    // The sub through a continuation, main through a fresh turn. Both
    // commands return once their turn is spawned, so both agents read busy
    // from here.
    harness
        .host
        .command(
            &session,
            Command::Prompt {
                agent: AgentId::Sub(1),
                content: vec![UserContent::text("keep going")],
            },
        )
        .await
        .expect("the retained sub-agent runs a continuation");
    harness.prompt(&session, "and answer me too").await;

    harness
        .host
        .command(
            &session,
            Command::Prompt {
                agent: AgentId::Sub(1),
                content: vec![UserContent::text("for the sub")],
            },
        )
        .await
        .expect("queues behind the sub's turn");
    harness
        .host
        .command(
            &session,
            Command::Steer {
                agent: AgentId::Main,
                text: "for main".to_string(),
            },
        )
        .await
        .expect("queues as steering behind main's turn");
    client.drain_into_fold();
    assert_eq!(
        queued(&client, AgentId::Sub(1)),
        (Vec::new(), vec!["for the sub".to_string()]),
        "both agents were busy, so both prompts queued",
    );
    assert_eq!(
        queued(&client, AgentId::Main),
        (vec!["for main".to_string()], Vec::new()),
    );

    // A client attaching now learns the same state from its `caught_up`
    // alone, one entry per agent that has something queued, main first.
    let joiner = Client::attach(&harness.host, &session).await;
    let queue = joiner.chat.queue();
    assert_eq!(
        queue
            .queues
            .iter()
            .map(|entry| entry.agent_id)
            .collect::<Vec<_>>(),
        vec![AgentId::Main, AgentId::Sub(1)],
    );
    assert_eq!(
        queued(&joiner, AgentId::Main),
        (vec!["for main".to_string()], Vec::new()),
    );
    assert_eq!(
        queued(&joiner, AgentId::Sub(1)),
        (Vec::new(), vec!["for the sub".to_string()]),
    );

    harness
        .host
        .command(&session, Command::Queue(QueueOp::Clear))
        .await
        .expect("clear");

    let mut updated: Vec<AgentId> = events(&client.drain_into_fold())
        .iter()
        .filter_map(|event| match event {
            AgentEvent::QueueUpdate { agent_id, .. } => Some(*agent_id),
            _ => None,
        })
        .collect();
    // Each update is a full snapshot for its own agent, so the order they
    // are published in carries nothing.
    updated.sort_by_key(|agent| match agent {
        AgentId::Main => (0, 0),
        AgentId::Sub(n) => (1, *n),
    });
    assert_eq!(
        updated,
        vec![AgentId::Main, AgentId::Sub(1)],
        "one update per agent that had something queued",
    );
    assert_eq!(
        harness
            .host
            .local_handles(&session)
            .await
            .expect("live session")
            .journal
            .all_waiting()
            .len(),
        0,
        "and the session holds nothing pending afterwards",
    );
    for agent in [AgentId::Main, AgentId::Sub(1)] {
        assert_eq!(
            queued(&client, agent),
            (Vec::new(), Vec::new()),
            "the client's own view of {agent:?} is empty too",
        );
    }

    client.pump_until_idle().await;
    harness.host.shutdown().await;
}

// ---------------------------------------------------------------------------
// 8. Synthesized settings frames
// ---------------------------------------------------------------------------

/// The notices of `agent`'s transcript that contain `text`, with the entry
/// each is of.
fn notices_saying(client: &Client, text: &str) -> Vec<Option<String>> {
    let rows = client.chat.transcript(AgentId::Main).unwrap().entries();
    let notices = rows.iter().filter_map(|row| match &row.kind {
        aj_app::chat::EntryKind::Notice(notice) if notice.text.contains(text) => {
            Some(notice.entry.clone())
        }
        _ => None,
    });
    notices.collect()
}

/// Apply to `client` what `outcome`, the answer to a command it issued,
/// asks it to show: the confirmation of a change that stored no entry, as
/// a notice of its own.
fn show_answer(client: &mut Client, outcome: &CommandOutcome) {
    if let CommandOutcome::Confirmed(text) = outcome {
        let event = AgentEvent::Notice {
            agent_id: AgentId::Main,
            text: text.clone(),
        };
        let _ = client.client.apply_local(&mut client.chat, event);
    }
}

/// A settings change on a stored thread, after a message, is an entry that
/// shows its notice. The host announces nothing beside it and answers the
/// command with no confirmation, so the client that issued it, a second
/// client that watches and one that attaches later each show the one row,
/// from the entry.
#[tokio::test]
async fn a_settings_change_on_a_stored_thread_shows_one_row_from_its_entry_to_every_client() {
    let harness = Harness::new(vec![finalized_text_message("hello back")]);
    let session = harness.create().await;
    let mut issuer = Client::attach(&harness.host, &session).await;
    let mut watcher = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "hi").await;
    issuer.pump_until_idle().await;
    watcher.pump_until_idle().await;

    let outcome = harness
        .host
        .command(
            &session,
            Command::Settings(SettingsChange {
                agent: AgentId::Main,
                persist: PersistAction::None,
                axis: SettingsAxis::Thinking(Some(aj_models::ThinkingConfig::High)),
            }),
        )
        .await
        .expect("thinking change");
    assert!(
        matches!(outcome, CommandOutcome::Accepted),
        "an entry shows the change, so the answer confirms nothing: {outcome:?}",
    );
    show_answer(&mut issuer, &outcome);
    let change = {
        let handles = harness.host.local_handles(&session).await.expect("live");
        let log = handles.log.lock().await;
        let all = log.all();
        let entries = all.entries_in_order();
        // The last one: the session's seed is such an entry too.
        let change = entries
            .iter()
            .rfind(|entry| matches!(entry.entry, aj_session::LogEntryKind::ThinkingChange { .. }));
        change.expect("the change is stored").id.clone()
    };
    for client in [&mut issuer, &mut watcher] {
        let frames = frames_until(
            &mut client.stream,
            "the settings state frame",
            |frame| matches!(frame, Frame::State { settings, .. } if settings.thinking == "high"),
        )
        .await;
        assert!(
            !events(&frames)
                .iter()
                .any(|event| matches!(event, AgentEvent::Notice { .. })),
            "nothing is announced beside the entry: {frames:?}",
        );
        for frame in frames {
            client.apply(frame);
        }
    }
    let joiner = Client::attach(&harness.host, &session).await;
    for client in [&issuer, &watcher, &joiner] {
        assert_eq!(
            notices_saying(client, "Thinking effort set to high"),
            vec![Some(change.clone())],
            "one row, of the settings entry",
        );
    }
    for client in [&watcher, &joiner] {
        assert_canonical_eq(
            &client.canonical(),
            &issuer.canonical(),
            "every client shows the settings notice from its entry",
        );
    }
    harness.host.shutdown().await;
}

#[tokio::test]
async fn thinking_display_is_live_only_and_survives_bundle_rebuilds() {
    let harness = Harness::new(Vec::new());
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    let handles = harness.host.local_handles(&session).await.expect("handles");
    let before = handles.log.lock().await.last_seq();

    let outcome = harness
        .host
        .command(
            &session,
            Command::Settings(SettingsChange {
                agent: AgentId::Main,
                persist: PersistAction::None,
                axis: SettingsAxis::ThinkingDisplay(Some(ConfigThinkingDisplay::Detailed)),
            }),
        )
        .await
        .expect("thinking display change");
    // The session records no entry for it, so the answer confirms it to the
    // client that asked, and every client reads it off `state`.
    assert!(
        matches!(&outcome, CommandOutcome::Confirmed(text) if text.contains("detailed")),
        "{outcome:?}",
    );
    let frames = frames_until(&mut client.stream, "the display state frame", |frame| {
        matches!(frame, Frame::State { settings, .. } if settings.thinking_display == "detailed")
    })
    .await;
    assert!(
        events(&frames).is_empty(),
        "nothing is announced for it: {frames:?}",
    );
    assert_eq!(
        handles.log.lock().await.last_seq(),
        before,
        "thinking display is not written to the log",
    );

    let mut real = scripted_model_info();
    real.provider = "openai".into();
    real.api = "openai-responses".into();
    real.id = "gpt-test".into();
    real.base_url = "https://api.example.test/v1".into();
    harness
        .host
        .command(
            &session,
            Command::Settings(SettingsChange {
                agent: AgentId::Main,
                persist: PersistAction::None,
                axis: SettingsAxis::Model(real),
            }),
        )
        .await
        .expect("model change");
    harness
        .host
        .command(
            &session,
            Command::Settings(SettingsChange {
                agent: AgentId::Main,
                persist: PersistAction::None,
                axis: SettingsAxis::Speed(Some(aj_models::types::Speed::Fast)),
            }),
        )
        .await
        .expect("speed change");

    let (display, reasoning_summary) = {
        let cfg = handles
            .run_config
            .lock()
            .expect("run config mutex poisoned");
        (
            cfg.main.thinking_display,
            cfg.main.stream_options.reasoning_summary.clone(),
        )
    };
    assert_eq!(display, Some(ConfigThinkingDisplay::Detailed));
    assert_eq!(
        reasoning_summary,
        Some(aj_models::types::ReasoningSummary::Detailed),
        "model and speed rebuilds preserve the session-tracked display",
    );
    harness.host.shutdown().await;
}

/// A session that is not stored is a draft, and what a client shows of it
/// is state: its settings and its context notice, on every `state` frame.
/// Nothing of it is sent as an entry or an event.
///
/// A settings change on the draft stores no entry, so the command's answer
/// confirms it to the client that issued it, which shows that as a notice
/// of its own. A second client reads the new setting off `state` and shows
/// no row, as does one that attaches later. When the first prompt stores
/// the session, every client shows the context once, from its entry, and
/// the settings entries of the draft, which precede the first message,
/// show no row to anyone.
#[tokio::test]
async fn a_settings_change_on_a_draft_is_confirmed_to_its_issuer_and_is_state_to_every_client() {
    let harness = Harness::new(vec![finalized_text_message("hello back")]);
    let session = harness.create().await;
    let mut issuer = Client::attach(&harness.host, &session).await;
    let mut watcher = Client::attach(&harness.host, &session).await;
    let contexts = |client: &Client| notices_saying(client, "Context:");
    let thinking = |client: &Client| {
        let settings = client.chat.footers().settings(AgentId::Main);
        settings.map(|settings| settings.thinking.clone())
    };
    for client in [&issuer, &watcher] {
        assert_eq!(
            contexts(client),
            vec![None],
            "the draft's context, of no entry"
        );
    }

    let outcome = harness
        .host
        .command(
            &session,
            Command::Settings(SettingsChange {
                agent: AgentId::Main,
                persist: PersistAction::None,
                axis: SettingsAxis::Thinking(Some(aj_models::ThinkingConfig::Low)),
            }),
        )
        .await
        .expect("thinking change");
    assert!(
        matches!(&outcome, CommandOutcome::Confirmed(text) if text.contains("low")),
        "no entry is stored, so the answer confirms the change: {outcome:?}",
    );
    show_answer(&mut issuer, &outcome);
    for client in [&mut issuer, &mut watcher] {
        let frames = frames_until(
            &mut client.stream,
            "the settings state frame",
            |frame| matches!(frame, Frame::State { settings, .. } if settings.thinking == "low"),
        )
        .await;
        let only_state = |frame: &Frame| matches!(frame, Frame::State { .. } | Frame::List { .. });
        assert!(
            frames.iter().all(only_state),
            "a draft sends its state and nothing else: {frames:?}",
        );
        for frame in frames {
            client.apply(frame);
        }
    }
    let mut joiner = Client::attach(&harness.host, &session).await;
    let low = "Thinking effort set to low";
    assert_eq!(notices_saying(&issuer, low), vec![None], "its own notice");
    for client in [&watcher, &joiner] {
        assert_eq!(notices_saying(client, low), Vec::<Option<String>>::new());
        assert_eq!(thinking(client).as_deref(), Some("low"));
        assert_eq!(contexts(client), vec![None]);
        aj_app::test_support::assert_convergent_eq(
            &client.canonical().convergent(),
            &issuer.canonical().convergent(),
            "a draft shows alike to the client that changed it and to the others",
        );
    }
    assert_canonical_eq(
        &joiner.canonical(),
        &watcher.canonical(),
        "attached to the draft later against watched it",
    );

    // The first prompt stores the session with its draft's entries.
    harness.prompt(&session, "hi").await;
    for client in [&mut issuer, &mut watcher, &mut joiner] {
        client.pump_until_idle().await;
    }
    let late = Client::attach(&harness.host, &session).await;
    for client in [&issuer, &watcher, &joiner, &late] {
        let shown = contexts(client);
        assert_eq!(shown.len(), 1, "the context shows once: {shown:?}");
        assert!(shown[0].is_some(), "and is its entry's now");
        let first = client.chat.transcript(AgentId::Main).unwrap().entries();
        assert!(
            matches!(&first[0].kind, aj_app::chat::EntryKind::Notice(notice)
                if notice.text.contains("Context:")),
            "it opens the transcript",
        );
        assert_no_dangling(&client.chat);
    }
    assert_eq!(
        notices_saying(&issuer, low),
        vec![None],
        "still its own one"
    );
    for client in [&watcher, &joiner, &late] {
        assert_eq!(notices_saying(client, low), Vec::<Option<String>>::new());
        assert_canonical_eq(
            &client.canonical(),
            &late.canonical(),
            "watched the draft being stored against attached afterwards",
        );
    }
    harness.host.shutdown().await;
}

/// A settings change the host cannot serve is an error, not an acceptance.
/// It stages nothing and publishes nothing, so a client told "accepted"
/// would render settings this host never adopted.
#[tokio::test]
async fn a_settings_change_that_did_not_apply_is_refused() {
    let harness = Harness::new(Vec::new());
    let session = harness.create().await;
    let mut stream = harness
        .host
        .attach(&[AttachRequest {
            session: session.clone(),
            cursor: None,
        }])
        .await
        .expect("attach");
    frames_until(&mut stream, "caught_up", |frame| {
        matches!(frame, Frame::CaughtUp { .. })
    })
    .await;

    // A model whose api nothing in the auth store can build a provider for.
    let mut unbuildable = scripted_model_info();
    unbuildable.provider = "no-such-api".to_string();
    let err = harness
        .host
        .command(
            &session,
            Command::Settings(SettingsChange {
                agent: AgentId::Main,
                persist: PersistAction::None,
                axis: SettingsAxis::Model(unbuildable),
            }),
        )
        .await
        .expect_err("a model the host cannot build is refused");
    assert!(matches!(err, HostError::Unsupported(_)), "got {err:?}");

    // A sub-agent that does not exist has no thread to record it on.
    let err = harness
        .host
        .command(
            &session,
            Command::Settings(SettingsChange {
                agent: AgentId::Sub(7),
                persist: PersistAction::None,
                axis: SettingsAxis::Thinking(Some(aj_models::ThinkingConfig::High)),
            }),
        )
        .await
        .expect_err("a settings change for an agent the branch does not show is refused");
    assert!(matches!(err, HostError::Conflict { .. }), "got {err:?}");

    let handles = harness
        .host
        .local_handles(&session)
        .await
        .expect("live session");
    {
        let cfg = handles
            .run_config
            .lock()
            .expect("run config mutex poisoned");
        assert_eq!(
            cfg.main.model_key,
            ("scripted".to_string(), "scripted".to_string()),
            "the refused change staged nothing",
        );
    }
    assert!(
        drained(&mut stream)
            .iter()
            .all(|frame| !matches!(frame, Frame::Event { .. })),
        "and published no event frames",
    );
    harness.host.shutdown().await;
}

// ---------------------------------------------------------------------------
// 9. Command semantics
// ---------------------------------------------------------------------------

/// A prompt runs a turn when the agent is idle and queues when it is busy,
/// exactly like the local submit gesture.
#[tokio::test]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: paced streaming on the successful path"
)]
async fn a_prompt_runs_when_idle_and_queues_when_busy() {
    let harness = Harness::with_provider(scripted(
        vec![
            finalized_text_message("a slowly streamed answer"),
            finalized_text_message("and the follow-up answer"),
        ],
        1,
        Duration::from_millis(20),
    ));
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;

    harness.prompt(&session, "first").await;
    harness.prompt(&session, "queued").await;
    let handles = harness
        .host
        .local_handles(&session)
        .await
        .expect("live session");
    assert_eq!(
        queued_counts(&handles.journal),
        (0, 1),
        "the second prompt queued as a follow-up",
    );

    // The post-turn wake starts the follow-up turn before `working` ever
    // drops, so one settle covers both turns.
    client.pump_until_idle().await;
    assert_eq!(
        queued_counts(&handles.journal),
        (0, 0),
        "the wake drained the queue",
    );
    let state = format!("{:?}", client.canonical());
    assert!(
        state.contains("a slowly streamed answer") && state.contains("the follow-up answer"),
        "both turns ran: {state}",
    );
    harness.host.shutdown().await;
}

/// Cancelling a running turn stops the work it had left: the tool call the
/// streaming message carries is never executed and the inference that would
/// have answered it never runs, and the host publishes the notice that says
/// so.
///
/// The script is the oracle for "stopped". Its second message is only
/// reachable through the tool call in the first, so a cancel that did
/// nothing would consume it, and `ExhaustedBehavior::Panic` means the script
/// is exactly as long as an uncancelled turn needs.
#[tokio::test]
async fn a_cancel_stops_the_turn_and_publishes_its_notice() {
    let harness = Harness::with_provider(scripted(
        vec![
            calling(
                "let me check the list first",
                "call-1",
                "get_goal",
                serde_json::json!({}),
            ),
            finalized_text_message("the answer after the tool"),
        ],
        1,
        Duration::from_millis(30),
    ));
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "check the goal").await;
    // Cancel while the first message is still streaming, so its tool call
    // has not been dispatched yet.
    frames_until(&mut client.stream, "the turn to start streaming", |frame| {
        matches!(
            frame,
            Frame::Event { event, .. }
                if matches!(event.known(), Some(AgentEvent::MessageUpdate { .. }))
        )
    })
    .await
    .into_iter()
    .for_each(|frame| {
        let _ = client.client.apply(&mut client.chat, frame);
    });

    harness
        .host
        .command(
            &session,
            Command::Cancel {
                agent: AgentId::Main,
            },
        )
        .await
        .expect("cancel");
    let frames = client.pump_until_idle().await;

    assert!(
        notice(&frames, CANCELLED),
        "the cancel is confirmed on the stream: {:?}",
        events(&frames).iter().map(event_kind).collect::<Vec<_>>(),
    );
    assert_eq!(
        tool_cells(&client.chat, AgentId::Main),
        Vec::<String>::new(),
        "the cancelled turn never dispatched its tool call",
    );
    let answers = assistant_rows(&client.chat, AgentId::Main);
    assert!(
        !answers
            .iter()
            .any(|text| text.contains("the answer after the tool")),
        "and never ran the inference that would have answered it: {answers:?}",
    );
    harness.host.shutdown().await;
}

/// Cancelling the parent also stops the foreground child it owns.
#[tokio::test]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: paced streaming on the successful path"
)]
async fn cancelling_main_stops_its_foreground_sub() {
    let harness = Harness::with_provider(scripted(
        vec![
            calling(
                "delegating",
                "call-sub",
                "agent",
                serde_json::json!({"task": "take your time"}),
            ),
            finalized_text_message("a slowly streamed sub answer"),
            finalized_text_message("done"),
        ],
        1,
        Duration::from_millis(30),
    ));
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "delegate it").await;

    // Wait until the sub-agent's run has started, then cancel its parent.
    frames_until(&mut client.stream, "the sub-agent to start", |frame| {
        matches!(
            frame,
            Frame::Event { event, .. }
                if matches!(event.known(), Some(AgentEvent::AgentStart { agent_id: AgentId::Sub(1), .. }))
        )
    })
    .await
    .into_iter()
    .for_each(|frame| {
        let _ = client.client.apply(&mut client.chat, frame);
    });
    harness
        .host
        .command(
            &session,
            Command::Cancel {
                agent: AgentId::Main,
            },
        )
        .await
        .expect("cancel the parent");

    let frames = client.pump_until_idle().await;
    assert!(!client.client.working(), "the main turn stopped",);
    assert!(
        notice(&frames, CANCELLED),
        "the main turn was cancelled: {:?}",
        events(&frames).iter().map(event_kind).collect::<Vec<_>>(),
    );
    let sub_reply = assistant_rows(&client.chat, AgentId::Sub(1));
    assert!(
        !sub_reply
            .iter()
            .any(|text| text.contains("a slowly streamed sub answer")),
        "the child's own run was cut short mid-stream: {sub_reply:?}",
    );
    let answers = assistant_rows(&client.chat, AgentId::Main);
    assert!(
        !answers.iter().any(|text| text == "done"),
        "and the parent never ran its concluding inference: {answers:?}",
    );
    // A sub whose run was cut short emits no `AgentEnd` of its own, so the
    // reap at the parent turn's join sweeps it and the host publishes the
    // conclusion as the event it stands for. Without that frame the box would
    // spin forever, and a client cannot conclude one by reaching into its own
    // model.
    let (status, finished) = sub_box(&client.canonical(), 1);
    assert_ne!(
        status,
        aj_app::chat::SubAgentStatus::Running,
        "the swept sub's box is concluded",
    );
    assert!(finished, "and its runtime clock stopped");
    assert_no_dangling(&client.chat);
    harness.host.shutdown().await;
}

/// A host whose background sub-agent run outlives its parent turn.
///
/// Parent and child have independent scripts: scheduler order must not decide
/// which agent receives which answer. At one character per tick, the long answer
/// keeps its run going both while the parent's turn streams its short answer
/// and after that turn has ended. That lets one fixture serve both states a
/// gesture can arrive in.
///
/// The trailing message is the parent acknowledging the task's completion
/// notice: a `TaskEnd` wakes its owner whatever the task's status, so a
/// killed run costs the same inferences a completed one does.
fn detached_sub_harness() -> Harness {
    const TASK: &str = "look into it";
    struct DetachedProvider {
        parent: Arc<ScriptedProvider>,
        child: Arc<ScriptedProvider>,
    }
    impl aj_models::provider::Provider for DetachedProvider {
        fn stream(
            &self,
            model: &aj_models::registry::ModelInfo,
            context: &aj_models::types::Context,
            options: &aj_models::types::StreamOptions,
        ) -> aj_models::streaming::AssistantMessageEventStream {
            let child = matches!(context.messages.first(),
                Some(aj_models::types::Message::User(user))
                    if user.content.iter().any(|content| matches!(content,
                        UserContent::Text(text) if text.text == TASK)));
            let provider = if child { &self.child } else { &self.parent };
            provider.stream(model, context, options)
        }

        fn stream_simple(
            &self,
            model: &aj_models::registry::ModelInfo,
            context: &aj_models::types::Context,
            options: &aj_models::types::SimpleStreamOptions,
        ) -> aj_models::streaming::AssistantMessageEventStream {
            self.stream(model, context, &options.base)
        }
    }
    let parent = scripted(
        vec![
            calling(
                "kicking that off",
                "call-bg",
                "agent",
                serde_json::json!({"task": TASK, "run_in_background": true}),
            ),
            finalized_text_message(PARENT_ANSWER),
            finalized_text_message("noted, thanks"),
        ],
        1,
        Duration::from_millis(20),
    );
    let mut run = snapshot(Arc::clone(&parent));
    run.main.provider = Arc::new(DetachedProvider {
        parent,
        child: scripted(
            vec![finalized_text_message(CHILD_ANSWER)],
            1,
            Duration::from_millis(20),
        ),
    });
    Harness::with_run_config(run, Vec::new(), None, None)
}

/// The parent's own answer, which the child's ending must never touch.
const PARENT_ANSWER: &str = "meanwhile, here is the answer";

/// The detached child's whole answer, long enough to outlast the parent's
/// turn at one character per tick. A run nothing ends delivers it and an
/// ended one does not, which is what makes it evidence either way.
const CHILD_ANSWER: &str = "a child answer streamed one character at a time, at length, \
                            so that the run it belongs to is still going when the parent \
                            turn that spawned it has already finished its own";

/// Which gesture ends the detached run.
#[derive(Clone, Copy, Debug)]
enum EndDetached {
    /// `Command::Cancel` on the sub-agent, the client's Ctrl+C.
    Cancel,
    /// `Command::KillTask` on the task carrying its run.
    KillTask,
}

/// The state of the run's parent turn when the gesture arrives.
///
/// Both are reachable and they are not the same test. Under `Ended`, no
/// turn's token can reach the run. Under `Live`, a cascade would do
/// collateral damage to a turn the user never aimed at.
#[derive(Clone, Copy, Debug, PartialEq)]
enum ParentTurn {
    Live,
    Ended,
}

/// Deterministic observations of how a detached run ended.
///
/// The equivalence test compares this value across two independent runs, so
/// fields belong here only when their value does not depend on timing.
#[derive(Debug, PartialEq)]
struct DetachedEnding {
    task: TaskStatus,
    task_report: Option<String>,
    box_status: aj_app::chat::SubAgentStatus,
    box_report: Option<String>,
    box_finished: bool,
    /// task notifications, `(outcome, body)` in transcript order.
    task_notices: Vec<(aj_agent::message::TaskOutcome, String)>,
    /// Plain notices per agent. A conclusion invented for one of the two
    /// gestures would land here.
    notices: Vec<(AgentId, String)>,
    /// Error events published while the run was ending. A parent wake that
    /// panics, including from an exhausted script, must not pass for a clean
    /// ending.
    errors: Vec<String>,
    child_answered_in_full: bool,
    parent_answered_in_full: bool,
}

/// Run [`detached_sub_harness`] until the child's run is detached and live with
/// its parent turn in state `parent`, end the run with `gesture`, and report
/// the ending.
async fn end_detached_sub(gesture: EndDetached, parent: ParentTurn) -> DetachedEnding {
    let harness = detached_sub_harness();
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    let mut observed = Vec::new();
    // Both providers are scripted and log appends are synchronous. Advance
    // their relative pacing without ageing the host's real idle-grace clock.
    tokio::time::pause();
    harness
        .prompt(&session, "look into it in the background")
        .await;
    // Both facts matter to the route, so both are waited for: a run caught
    // under a live parent turn can still be reached by the cascade, and one
    // caught after that turn ended cannot. The wait gives up the moment the
    // run is over, so a fixture that missed its window says so instead of
    // quietly measuring the other state.
    let live_task = bounded("the child's run to detach", async {
        loop {
            if let Some(id) = running_agent_task(&harness, &session).await {
                return id;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    let task = bounded("the child's run to reach the state under test", async {
        loop {
            observed.extend(client.drain_into_fold());
            let working = client.client.working();
            let reached = match parent {
                ParentTurn::Live => working,
                ParentTurn::Ended => !working,
            };
            if reached {
                return Some(live_task);
            }
            if running_agent_task(&harness, &session).await.is_none() {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    let task = task.unwrap_or_else(|| {
        panic!(
            "the child's run ended before its parent turn was {parent:?}, \
             so this run measures the other state instead of the one it names",
        )
    });

    let command = match gesture {
        EndDetached::Cancel => Command::Cancel {
            agent: AgentId::Sub(1),
        },
        EndDetached::KillTask => Command::KillTask { task },
    };
    let outcome = harness.host.command(&session, command).await;
    assert!(
        matches!(outcome, Ok(CommandOutcome::Accepted)),
        "{gesture:?} was accepted: {outcome:?}",
    );

    let frames = settle(&harness, &session, &mut client.stream).await;
    for frame in &frames {
        let _ = client.client.apply(&mut client.chat, frame.clone());
    }
    observed.extend(frames);
    let state = client.canonical();
    let (box_status, box_finished) = sub_box(&state, 1);
    let task_status = harness
        .host
        .local_handles(&session)
        .await
        .expect("live")
        .task_registry
        .snapshot()
        .into_iter()
        .find(|row| row.id == task)
        .expect("the task is still in the table")
        .status;
    // The report reaches the model through the task tool, which reads it
    // from the registry.
    let (_, read) = harness
        .host
        .local_handles(&session)
        .await
        .expect("live")
        .task_registry
        .read(task)
        .expect("the task is still registered");
    let ending = DetachedEnding {
        task: task_status,
        task_report: read.report,
        box_status,
        box_report: sub_report(&state, 1),
        box_finished,
        task_notices: task_notices(&state),
        notices: all_notices(&state),
        errors: errors(&only(observed, &session)),
        child_answered_in_full: assistant_rows(&client.chat, AgentId::Sub(1))
            .iter()
            .any(|text| text.contains(CHILD_ANSWER)),
        parent_answered_in_full: assistant_rows(&client.chat, AgentId::Main)
            .iter()
            .any(|text| text.contains(PARENT_ANSWER)),
    };
    assert_no_dangling(&client.chat);
    tokio::time::resume();
    harness.host.shutdown().await;
    ending
}

/// The id of the session's live agent-kind task for `Sub(1)`, if it has one.
async fn running_agent_task(harness: &Harness, session: &str) -> Option<aj_agent::tool::TaskId> {
    harness
        .host
        .local_handles(session)
        .await
        .expect("live session")
        .task_registry
        .snapshot()
        .iter()
        .find(|row| {
            matches!(row.kind, TaskKind::Agent { agent_id: 1, .. })
                && row.status == TaskStatus::Running
        })
        .map(|row| row.id)
}

/// The `(outcome, body)` of every task notification the main transcript
/// carries, in order.
fn task_notices(state: &CanonicalState) -> Vec<(aj_agent::message::TaskOutcome, String)> {
    state
        .agent(AgentId::Main)
        .expect("main transcript")
        .entries
        .iter()
        .filter_map(|entry| match entry {
            aj_app::test_support::CanonicalEntry::TaskNotification { outcome, body, .. } => {
                Some((*outcome, body.clone()))
            }
            _ => None,
        })
        .collect()
}

/// The text of every plain notice the transcript carries, per agent, in
/// order, less the context notice every session opens with. Both agents,
/// because a notice is tagged with the agent it is about: one raised for the
/// child would never show up in the parent's rows.
fn all_notices(state: &CanonicalState) -> Vec<(AgentId, String)> {
    state
        .agents
        .iter()
        .flat_map(|agent| {
            agent.entries.iter().filter_map(move |entry| match entry {
                aj_app::test_support::CanonicalEntry::Notice { text, .. }
                    if !text.starts_with("Context:") =>
                {
                    Some((agent.agent, text.clone()))
                }
                _ => None,
            })
        })
        .collect()
}

/// A detached run is cut short and concludes cleanly without cancelling its
/// parent's turn. These absolute outcomes also rule out two equally wrong
/// endings passing the gesture comparison.
fn assert_detached_sub_was_killed(ending: &DetachedEnding, parent: ParentTurn) {
    assert!(
        !ending.child_answered_in_full,
        "the child's run was cut short: {ending:?}",
    );
    assert_eq!(
        ending.task,
        TaskStatus::Killed,
        "the task carrying the run left Running: {ending:?}",
    );
    assert_ne!(
        ending.box_status,
        aj_app::chat::SubAgentStatus::Running,
        "the child's box concluded: {ending:?}",
    );
    assert!(
        ending.box_finished,
        "and its runtime clock stopped: {ending:?}",
    );
    assert_eq!(
        ending.box_report.as_deref(),
        Some("sub-agent failed: turn aborted by client"),
        "the box uses the same failed conclusion a task kill already shows: {ending:?}",
    );
    assert_eq!(
        ending.task_notices,
        vec![(
            aj_agent::message::TaskOutcome::Killed,
            "Background task #1 finished: agent 1 — killed".to_string(),
        )],
        "the parent heard the run end, once, as a kill: {ending:?}",
    );
    assert!(
        ending.notices.is_empty(),
        "the cancel invented no conclusion beside the task kill's: {ending:?}",
    );
    assert_eq!(
        ending.task_report, None,
        "and a killed run stores no report, its status line says everything: {ending:?}",
    );
    assert!(
        ending.errors.is_empty(),
        "the ending was clean, no turn task died on the way: {ending:?}",
    );
    if parent == ParentTurn::Live {
        assert!(
            ending.parent_answered_in_full,
            "the parent's own turn ran to the end of its answer: {ending:?}",
        );
    }
}

/// The cancel gesture and the task surface's kill are two gestures for one
/// act, so they are indistinguishable in outcome.
///
/// This is what "the cancel delegates" means as opposed to "the cancel
/// reimplements": one fixture, two paths, the whole observable ending
/// compared, in both states the parent turn can be in. A second conclusion
/// invented for a cancelled run, whether a status, a box report, a
/// task notification or a notice of its own, fails here.
#[tokio::test]
async fn a_cancelled_detached_sub_ends_exactly_as_a_killed_task_does() {
    for parent in [ParentTurn::Ended, ParentTurn::Live] {
        let cancelled = end_detached_sub(EndDetached::Cancel, parent).await;
        let killed = end_detached_sub(EndDetached::KillTask, parent).await;
        assert_detached_sub_was_killed(&cancelled, parent);
        assert_detached_sub_was_killed(&killed, parent);
        assert_eq!(
            cancelled, killed,
            "with the parent turn {parent:?}, the cancel gesture ended the run \
             the way the task kill does",
        );
    }
}

/// A cancel of a sub-agent the host is driving cancels that turn, even while
/// the sub also has a background task in flight.
///
/// The route reads the driven turn first for exactly this state, which is
/// reachable in the window where a detached run has emitted its `AgentEnd`
/// but its task has not yet flipped terminal: a queued follow-up wakes the
/// sub there, and the registry still reports a `Running` task. Consulting the
/// registry first would kill an all-but-finished run, leave the continuation
/// going, and report `Accepted` for it.
#[tokio::test]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: paced streaming on the successful path"
)]
async fn a_cancel_of_a_driven_sub_takes_the_turn_not_its_task() {
    let mut script = sub_agent_turn();
    // The continuation, slow enough to be cancelled mid-stream.
    script.push(finalized_text_message(
        "a continuation the cancel is meant to cut short",
    ));
    let harness = Harness::with_provider(scripted(script, 1, Duration::from_millis(20)));
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "delegate it").await;
    client.pump_until_idle().await;

    // The registry entry stands in for the window above, which no fixture
    // can hold open: what matters to the route is that a `Running`
    // agent-kind task for `Sub(1)` exists while its turn is driven.
    let handles = harness
        .host
        .local_handles(&session)
        .await
        .expect("live session");
    let (task, task_cancel) = handles.task_registry.register_unowned_for_test(
        AgentId::Main,
        "call-bg".into(),
        TaskKind::Agent {
            agent_id: 1,
            task: "look into it".into(),
        },
        "agent 1".into(),
        Arc::new(FixedTaskOutput),
    );
    harness
        .host
        .command(
            &session,
            Command::Prompt {
                agent: AgentId::Sub(1),
                content: vec![UserContent::text("carry on")],
            },
        )
        .await
        .expect("the retained sub takes a continuation");
    frames_until(&mut client.stream, "the continuation to start", |frame| {
        matches!(
            frame,
            Frame::Event { event, .. }
                if matches!(event.known(), Some(AgentEvent::AgentStart { agent_id: AgentId::Sub(1), .. }))
        )
    })
    .await
    .into_iter()
    .for_each(|frame| {
        let _ = client.client.apply(&mut client.chat, frame);
    });

    harness
        .host
        .command(
            &session,
            Command::Cancel {
                agent: AgentId::Sub(1),
            },
        )
        .await
        .expect("cancel the continuation");
    // Waited for by draining rather than by an idle `state` frame:
    // `working` tracks the main agent, and this session's main turn ended
    // before the continuation ever started. Either outcome ends the wait, so
    // the assertions below name the harm rather than timing out on it.
    let mut frames = Vec::new();
    bounded("the continuation to end", async {
        loop {
            frames.extend(client.drain_into_fold());
            if task_cancel.is_cancelled() || notice(&frames, CANCELLED) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;

    assert!(
        !task_cancel.is_cancelled(),
        "the cancel took the turn route and left the task's token alone",
    );
    assert!(
        notice(&frames, CANCELLED),
        "the driven continuation was cancelled: {:?}",
        events(&frames).iter().map(event_kind).collect::<Vec<_>>(),
    );
    let replies = assistant_rows(&client.chat, AgentId::Sub(1));
    assert!(
        !replies
            .iter()
            .any(|text| text.contains("a continuation the cancel is meant to cut short")),
        "its stream was cut short: {replies:?}",
    );
    assert_eq!(
        handles.task_registry.status(task),
        Some(TaskStatus::Running),
        "and the sub's background task was left alone, being nobody's cancel target",
    );
    // This fixture stages registry state without a detached driver. Settle that
    // synthetic entry before host teardown, which cannot reap work that does
    // not exist.
    handles.task_registry.set_status(task, TaskStatus::Killed);
    harness.host.shutdown().await;
}

/// A terminal agent-task entry makes cancel an idempotent acceptance even
/// while the lifecycle still carries an open `AgentStart` mark.
///
/// This is the completion boundary between the detached and idle cases. The
/// task driver records its terminal status after emitting `AgentEnd`, and the
/// driver's request path drains that queued event before judging a command.
/// This test stages the stricter state directly, a terminal entry plus the
/// still-open mark and no queued `AgentEnd`, to pin the registry fallback as
/// well. Neither ordering can turn a normal completion into a conflict or
/// fire the task token again.
#[tokio::test]
async fn a_terminal_agent_task_closes_the_completion_race() {
    let harness = Harness::with_provider(scripted(sub_agent_turn(), 0, Duration::ZERO));
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "delegate it").await;
    client.pump_until_idle().await;

    let handles = harness
        .host
        .local_handles(&session)
        .await
        .expect("live session");
    let (task, task_cancel) = handles.task_registry.register_unowned_for_test(
        AgentId::Main,
        "call-bg".into(),
        TaskKind::Agent {
            agent_id: 1,
            task: "look into it".into(),
        },
        "agent 1".into(),
        Arc::new(FixedTaskOutput),
    );
    handles
        .task_registry
        .set_status(task, TaskStatus::Exited(Some(0)));
    let sub = handles
        .registry
        .get(1)
        .expect("the finished sub's handle is retained");
    sub.lock()
        .await
        .emit_event(AgentEvent::AgentStart {
            agent_id: AgentId::Sub(1),
            assignment_pending: false,
        })
        .await;
    frames_until(&mut client.stream, "the terminal run's start mark", |frame| {
        matches!(
            frame,
            Frame::Event { event, .. }
                if matches!(event.known(), Some(AgentEvent::AgentStart { agent_id: AgentId::Sub(1), .. }))
        )
    })
    .await;

    let outcome = harness
        .host
        .command(
            &session,
            Command::Cancel {
                agent: AgentId::Sub(1),
            },
        )
        .await;
    assert!(
        matches!(outcome, Ok(CommandOutcome::Accepted)),
        "the terminal registry fact wins over a lifecycle mark still in flight: {outcome:?}",
    );
    assert!(
        !task_cancel.is_cancelled(),
        "an idempotent cancel does not fire the completed task's token",
    );
    harness.host.shutdown().await;
}

/// A cancel the host cannot make true is refused, not accepted.
///
/// The state is a turn nothing owns: the sub's turn is stored as working, no
/// turn is driving it, and it has no background task, so nothing here can
/// end what the store says is running. A dropped turn leaves this until its
/// parent's turn is joined, which is why it refuses out loud. Accepting would
/// show a client success over a run the host never touched.
#[tokio::test]
async fn a_cancel_that_can_end_nothing_refuses_instead_of_accepting() {
    let harness = Harness::with_provider(scripted(sub_agent_turn(), 0, Duration::ZERO));
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "delegate it").await;
    client.pump_until_idle().await;

    let handles = harness
        .host
        .local_handles(&session)
        .await
        .expect("live session");
    // This sub's run is over, so no turn and no task owns the state.
    handles
        .journal
        .set_turn(AgentId::Sub(1), aj_session::TurnState::Working)
        .await
        .expect("the store takes the turn state");

    let refusal = harness
        .host
        .command(
            &session,
            Command::Cancel {
                agent: AgentId::Sub(1),
            },
        )
        .await
        .expect_err("a cancel with nothing to cancel is refused");
    assert!(
        matches!(&refusal, HostError::Conflict { reason } if reason.contains("sub-agent 1")),
        "the refusal names the agent it could not stop: {refusal:?}",
    );
    harness.host.shutdown().await;
}

/// A cancel of an agent that is not running is accepted: the post-state it
/// names already holds, the same idempotency a kill of a finished task
/// grants. Without this the refusal above would be free to creep over
/// no-ops.
#[tokio::test]
async fn cancelling_an_idle_agent_is_accepted() {
    let harness = Harness::with_provider(scripted(sub_agent_turn(), 0, Duration::ZERO));
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "delegate it").await;
    client.pump_until_idle().await;

    for agent in [AgentId::Main, AgentId::Sub(1), AgentId::Sub(7)] {
        let outcome = harness
            .host
            .command(&session, Command::Cancel { agent })
            .await;
        assert!(
            matches!(outcome, Ok(CommandOutcome::Accepted)),
            "cancelling idle {agent:?} is accepted: {outcome:?}",
        );
    }
    harness.host.shutdown().await;
}

/// Compaction is refused while the main agent is busy.
#[tokio::test]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: paced streaming on the successful path"
)]
async fn compaction_is_refused_while_busy() {
    let harness = Harness::with_provider(scripted(
        vec![finalized_text_message("a slowly streamed answer")],
        1,
        Duration::from_millis(20),
    ));
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "hi").await;

    let err = harness
        .host
        .command(&session, Command::Compact { instructions: None })
        .await
        .expect_err("compaction while busy is refused");
    assert!(matches!(err, HostError::Conflict { .. }), "got {err:?}");
    client.pump_until_idle().await;
    harness.host.shutdown().await;
}

#[derive(Debug, PartialEq, Eq)]
struct CompactionAccountingSnapshot {
    log_len: usize,
    compactions: usize,
    durable_usage: [u64; 4],
    durable_compaction_usage: [u64; 4],
    live_rows: Vec<(Option<String>, [u64; 8])>,
    live_total: [u64; 4],
}

fn usage_dimensions(usage: &aj_models::types::Usage) -> [u64; 4] {
    [
        usage.input,
        usage.output,
        usage.cache_write,
        usage.cache_read,
    ]
}

/// Main's running total as its latest transcript usage row reports it.
fn latest_row_total(chat: &ChatState) -> [u64; 4] {
    chat.transcript(AgentId::Main)
        .expect("main transcript")
        .entries()
        .iter()
        .rev()
        .find_map(|entry| match &entry.kind {
            aj_app::chat::EntryKind::RoundUsage(row) => Some([
                row.usage.accumulated_input + row.usage.turn_input,
                row.usage.accumulated_output + row.usage.turn_output,
                row.usage.accumulated_cache_write + row.usage.turn_cache_write,
                row.usage.accumulated_cache_read + row.usage.turn_cache_read,
            ]),
            _ => None,
        })
        .unwrap_or_default()
}

async fn compaction_accounting_snapshot(
    harness: &Harness,
    session: &str,
    client: &Client,
) -> CompactionAccountingSnapshot {
    let handles = harness
        .host
        .local_handles(session)
        .await
        .expect("live session");
    let (log_len, compactions, durable_usage, durable_compaction_usage) = {
        let log = handles.log.lock().await;
        let stats = log.stats().unwrap();
        (
            log.len(),
            stats.compactions,
            stats.usage,
            stats.compaction_usage,
        )
    };
    let live_rows = client
        .chat
        .transcript(AgentId::Main)
        .expect("main transcript")
        .entries()
        .iter()
        .filter_map(|entry| match &entry.kind {
            aj_app::chat::EntryKind::RoundUsage(row) => Some((
                row.source_entry.clone(),
                [
                    row.usage.accumulated_input,
                    row.usage.turn_input,
                    row.usage.accumulated_output,
                    row.usage.turn_output,
                    row.usage.accumulated_cache_write,
                    row.usage.turn_cache_write,
                    row.usage.accumulated_cache_read,
                    row.usage.turn_cache_read,
                ],
            )),
            _ => None,
        })
        .collect();

    CompactionAccountingSnapshot {
        log_len,
        compactions,
        durable_usage: usage_dimensions(&durable_usage),
        durable_compaction_usage: usage_dimensions(&durable_compaction_usage),
        live_rows,
        live_total: latest_row_total(&client.chat),
    }
}

fn priced_compaction_message(text: &str, usage: [u64; 4]) -> AssistantMessage {
    let mut message = finalized_text_message(text);
    message.usage.input = usage[0];
    message.usage.output = usage[1];
    message.usage.cache_write = usage[2];
    message.usage.cache_read = usage[3];
    message.usage.total_tokens = usage.into_iter().sum();
    message
}

fn unsuccessful_summary(stop_reason: StopReason, error: &str, usage: [u64; 4]) -> AssistantMessage {
    let mut message = priced_compaction_message("uncommitted summary", usage);
    message.stop_reason = stop_reason;
    if matches!(message.stop_reason, StopReason::Error) {
        message.error = Some(AssistantError::new(ErrorCategory::InvalidRequest, error));
    }
    message
}

async fn prime_compaction_accounting_case(
    mut summarizer_messages: Vec<AssistantMessage>,
    keep_recent: u64,
) -> (Harness, String, Client, CompactionAccountingSnapshot) {
    let first = [10, 20, 30, 40];
    let second = [100, 200, 300, 400];
    let mut messages = vec![
        priced_compaction_message("first answer", first),
        priced_compaction_message(&format!("second answer {}", "X".repeat(4_000)), second),
    ];
    messages.append(&mut summarizer_messages);
    let harness = Harness::new(messages);
    harness
        .config
        .lock()
        .expect("config mutex poisoned")
        .compact_keep_recent = keep_recent;
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "one").await;
    client.pump_until_idle().await;
    harness.prompt(&session, "two").await;
    client.pump_until_idle().await;

    let before = compaction_accounting_snapshot(&harness, &session, &client).await;
    assert_eq!(before.compactions, 0, "the fixture starts pre-checkpoint");
    assert_eq!(before.live_rows.len(), 2, "two ordinary usage rows");
    assert_eq!(before.durable_usage, [110, 220, 330, 440]);
    assert_eq!(before.live_total, [110, 220, 330, 440]);
    (harness, session, client, before)
}

fn assert_unsuccessful_summary_frames(
    frames: &[Frame],
    expected_error: Option<&str>,
    expect_prefix_call: bool,
) {
    assert!(
        frames.iter().any(|frame| matches!(
            frame,
            Frame::Event { event, .. }
                if matches!(event.known(), Some(AgentEvent::CompactionStart { .. }))
        )),
        "the fixture entered compaction",
    );
    assert_eq!(
        frames.iter().any(|frame| matches!(
            frame,
            Frame::Event { event, .. }
                if matches!(event.known(), Some(AgentEvent::CompactionProgress {
                    phase: CompactionPhase::SummarizingTurnPrefix,
                    ..
                }))
        )),
        expect_prefix_call,
        "the fixture's split-turn precondition changed",
    );

    // How the compaction ended for a client: a failure is an entry, a
    // cancellation is announced, and neither wrote a checkpoint.
    let entries = placed(frames);
    let failures = entries
        .iter()
        .filter_map(|placed| match &placed.entry.entry {
            aj_session::LogEntryKind::CompactionFailed { error, .. } => Some(error.clone()),
            _ => None,
        });
    let failures: Vec<String> = failures.collect();
    let cancellations = events(frames)
        .iter()
        .filter(|event| matches!(event, AgentEvent::CompactionEnd { .. }))
        .count();
    assert_eq!(
        failures.len() + cancellations,
        1,
        "one terminal compaction event"
    );
    assert_eq!(
        failures.len() == 1,
        expected_error.is_some(),
        "failures are durable, cancellation is transient"
    );
    assert!(
        !entries.iter().any(|placed| matches!(
            placed.entry.entry,
            aj_session::LogEntryKind::Compaction { .. }
        )),
        "an unsuccessful end owns no checkpoint"
    );
    let error = failures.first().cloned();
    match expected_error {
        Some(expected) => assert!(
            error
                .as_deref()
                .is_some_and(|error| error.contains(expected)),
            "failed summary reports its error: {error:?}",
        ),
        None => assert!(error.is_none(), "cancellation is a neutral end"),
    }
}

/// A no-op compaction must not manufacture accounting while reporting that the
/// current branch already fits.
#[tokio::test]
async fn nothing_to_compact_leaves_every_usage_surface_unchanged() {
    let (harness, session, mut client, before) =
        prime_compaction_accounting_case(Vec::new(), u64::MAX).await;
    harness
        .host
        .command(&session, Command::Compact { instructions: None })
        .await
        .expect("compact accepted");
    let frames = client.pump_until_idle().await;
    assert!(frames.iter().any(|frame| matches!(
        frame,
        Frame::Event { event, .. }
            if matches!(event.known(), Some(AgentEvent::Notice { text, .. })
                if text.contains("Nothing to compact"))
    )));
    assert!(!frames.iter().any(|frame| matches!(
        frame,
        Frame::Event { event, .. }
            if matches!(event.known(), Some(AgentEvent::CompactionStart { .. }
                | AgentEvent::CompactionEnd { .. }))
    )));
    let after = compaction_accounting_snapshot(&harness, &session, &client).await;
    assert_eq!(after, before);
    harness.host.shutdown().await;
}

/// Failure and cancellation on the first summarizer call account nothing,
/// even when the terminal provider message carries nonzero usage. Only a
/// failure writes a transcript error.
#[tokio::test]
async fn first_unsuccessful_summary_leaves_every_usage_surface_unchanged() {
    for (stop_reason, error) in [
        (StopReason::Error, Some("first summary failed")),
        (StopReason::Aborted, None),
    ] {
        let terminal = unsuccessful_summary(
            stop_reason,
            error.unwrap_or("first summary canceled"),
            [1_000, 2_000, 3_000, 4_000],
        );
        let (harness, session, mut client, before) =
            prime_compaction_accounting_case(vec![terminal], 100).await;
        harness
            .host
            .command(&session, Command::Compact { instructions: None })
            .await
            .expect("compact accepted");
        let frames = client.pump_until_idle().await;
        assert_unsuccessful_summary_frames(&frames, error, false);
        let after = compaction_accounting_snapshot(&harness, &session, &client).await;
        assert_eq!(
            after,
            CompactionAccountingSnapshot {
                log_len: before.log_len + usize::from(error.is_some()),
                ..before
            }
        );
        harness.host.shutdown().await;
    }
}

/// A successful first summary remains uncommitted spend when the required
/// split-turn summary fails or is canceled before checkpoint persistence.
#[tokio::test]
async fn unsuccessful_split_summary_leaves_every_usage_surface_unchanged() {
    for (stop_reason, error) in [
        (StopReason::Error, Some("split summary failed")),
        (StopReason::Aborted, None),
    ] {
        let summary = priced_compaction_message("SUMMARY", [1_000, 2_000, 3_000, 4_000]);
        let terminal = unsuccessful_summary(
            stop_reason,
            error.unwrap_or("split summary canceled"),
            [10_000, 20_000, 30_000, 40_000],
        );
        let (harness, session, mut client, before) =
            prime_compaction_accounting_case(vec![summary, terminal], 100).await;
        harness
            .host
            .command(&session, Command::Compact { instructions: None })
            .await
            .expect("compact accepted");
        let frames = client.pump_until_idle().await;
        assert_unsuccessful_summary_frames(&frames, error, true);
        let after = compaction_accounting_snapshot(&harness, &session, &client).await;
        assert_eq!(
            after,
            CompactionAccountingSnapshot {
                log_len: before.log_len + usize::from(error.is_some()),
                ..before
            }
        );
        harness.host.shutdown().await;
    }
}

/// The info overlay reads the durable log, so its totals include every
/// sub-agent's spend, blocking or background, not only Main's.
#[tokio::test]
async fn info_overlay_usage_includes_blocking_and_background_sub_agents() {
    for (label, mut scripts) in [
        ("blocking", sub_agent_turn()),
        ("background", background_sub_turn()),
    ] {
        // Distinct powers of ten make every response's share visible in the
        // total, whichever agent consumed it.
        let mut expected = 0;
        for (index, message) in scripts.iter_mut().enumerate() {
            message.usage.input = 10u64.pow(u32::try_from(index).expect("few scripts"));
            message.usage.total_tokens = message.usage.input;
            expected += message.usage.input;
        }
        let harness = Harness::new(scripts);
        let session = harness.create().await;
        let mut stream = harness
            .host
            .attach(&[attach_request(&session)])
            .await
            .expect("attach");
        frames_until(&mut stream, "caught_up", |frame| {
            matches!(frame, Frame::CaughtUp { .. })
        })
        .await;
        harness.prompt(&session, "delegate it").await;
        until_idle(&mut stream).await;
        settle(&harness, &session, &mut stream).await;

        let handles = harness
            .host
            .local_handles(&session)
            .await
            .expect("live session");
        let log = handles.log.lock().await;
        let sub_agent_input: u64 = log
            .all()
            .entries_in_order()
            .iter()
            .filter(|entry| entry.thread == aj_session::ThreadKind::Sub)
            .filter_map(|entry| match &entry.entry {
                aj_session::LogEntryKind::Message { message } => match message.as_stored_wire() {
                    Some(aj_models::types::Message::Assistant(assistant)) => {
                        Some(assistant.usage.input)
                    }
                    _ => None,
                },
                _ => None,
            })
            .sum();
        assert!(
            sub_agent_input > 0,
            "{label}: the fixture must bill the sub-agent's thread"
        );
        let rows = aj_app::session_info::digest(
            &aj_app::session_info::to_wire(&log.stats().unwrap()),
            None,
        );
        let input = rows.iter().find_map(|row| match row {
            aj_app::session_info::InfoRow::Kv { key, value } if key == "input" => {
                Some(value.clone())
            }
            _ => None,
        });
        assert_eq!(
            input,
            Some(expected.to_string()),
            "{label}: the overlay counts Main and sub-agent responses alike"
        );
        drop(log);
        harness.host.shutdown().await;
    }
}

/// Committed compaction spend reaches the live client once, while the
/// checkpoint remains its durable owner across reattachment.
#[tokio::test]
async fn compaction_usage_converges_live_shutdown_durable_and_replay() {
    fn priced(text: &str, usage: [u64; 4]) -> AssistantMessage {
        let mut message = finalized_text_message(text);
        message.usage.input = usage[0];
        message.usage.output = usage[1];
        message.usage.cache_write = usage[2];
        message.usage.cache_read = usage[3];
        message.usage.total_tokens = usage.into_iter().sum();
        message
    }

    fn usage_sources(chat: &ChatState) -> Vec<Option<String>> {
        chat.transcript(AgentId::Main)
            .expect("main transcript")
            .entries()
            .iter()
            .filter_map(|entry| match &entry.kind {
                aj_app::chat::EntryKind::RoundUsage(usage) => Some(usage.source_entry.clone()),
                _ => None,
            })
            .collect()
    }

    fn compaction_rows(chat: &ChatState) -> usize {
        chat.transcript(AgentId::Main)
            .expect("main transcript")
            .entries()
            .iter()
            .filter(|entry| matches!(entry.kind, aj_app::chat::EntryKind::Compaction(_)))
            .count()
    }

    let normal_first = [10, 20, 30, 40];
    let normal_second = [100, 200, 300, 400];
    let summary = [1_000, 2_000, 3_000, 4_000];
    let prefix = [10_000, 20_000, 30_000, 40_000];
    let compaction_total = [11_000, 22_000, 33_000, 44_000];
    let compacted_total = [11_110, 22_220, 33_330, 44_440];
    let later = [10, 1, 5, 70];
    let final_total = [11_120, 22_221, 33_335, 44_510];
    let prefix_response = priced("PREFIX", prefix);
    let harness = Harness::new(vec![
        priced("first answer", normal_first),
        priced(
            &format!("second answer {}", "X".repeat(4_000)),
            normal_second,
        ),
        priced("SUMMARY", summary),
        prefix_response,
        priced("later answer", later),
    ]);
    harness
        .config
        .lock()
        .expect("config mutex poisoned")
        .compact_keep_recent = 100;
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "one").await;
    client.pump_until_idle().await;
    harness.prompt(&session, "two").await;
    client.pump_until_idle().await;
    let before_sources = usage_sources(&client.chat);
    assert_eq!(before_sources.len(), 2, "two ordinary assistant rows");
    let older_cursor = client.client.cursor().expect("pre-compaction cursor");

    harness
        .host
        .command(&session, Command::Compact { instructions: None })
        .await
        .expect("compact on an idle session");
    let frames = client.pump_until_idle().await;

    let checkpoints: Vec<_> = placed(&frames)
        .into_iter()
        .filter_map(|placed| match &placed.entry.entry {
            aj_session::LogEntryKind::Compaction { summary, usage, .. } => Some((
                placed.seq,
                placed.entry.id.clone(),
                summary.clone(),
                usage.clone(),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(checkpoints.len(), 1, "one complete checkpoint");
    let (checkpoint_seq, checkpoint_id, summary, usage) = checkpoints[0].clone();
    assert!(!summary.is_empty(), "the checkpoint carries its summary");
    // The checkpoint as a client is given it: the entry, with its position.
    let checkpoint_events = |frames: &[Frame]| {
        placed(frames)
            .into_iter()
            .filter(|placed| placed.entry.id == checkpoint_id)
            .map(|placed| placed_json(&placed))
            .collect::<Vec<_>>()
    };
    let live_checkpoint = checkpoint_events(&frames);
    assert_eq!(live_checkpoint.len(), 1);
    assert_eq!(
        [
            usage.input,
            usage.output,
            usage.cache_write,
            usage.cache_read
        ],
        compaction_total,
    );
    assert!(
        !stored_messages(&frames).iter().any(|(_, message)| matches!(
            message.as_stored_wire(),
            Some(aj_models::types::Message::Assistant(response))
                if response.usage.input == compaction_total[0]
        )),
        "checkpoint spend is never a response's usage",
    );

    let handles = harness
        .host
        .local_handles(&session)
        .await
        .expect("live session");
    let log = handles.log.lock().await;
    let all = log.all();
    let entries = all.entries_in_order();
    let index = usize::try_from(checkpoint_seq).expect("seq fits usize") - 1;
    let entry = entries.get(index).expect("an entry at that position");
    assert_eq!(entry.id, checkpoint_id);
    let (checkpoint_usage, checkpoint_summary) = match &entry.entry {
        aj_session::LogEntryKind::Compaction { usage, summary, .. } => (usage, summary),
        other => panic!("the tagged entry is the compaction checkpoint: {other:?}"),
    };
    assert!(
        checkpoint_summary.contains("PREFIX"),
        "the cut took the two-call split-turn path: {checkpoint_summary}",
    );
    assert_eq!(
        [
            checkpoint_usage.input,
            checkpoint_usage.output,
            checkpoint_usage.cache_write,
            checkpoint_usage.cache_read,
        ],
        compaction_total,
    );
    let stats = log.stats().unwrap();
    assert_eq!(
        [
            stats.compaction_usage.input,
            stats.compaction_usage.output,
            stats.compaction_usage.cache_write,
            stats.compaction_usage.cache_read,
        ],
        compaction_total,
    );
    assert_eq!(
        [
            stats.usage.input,
            stats.usage.output,
            stats.usage.cache_write,
            stats.usage.cache_read,
        ],
        compacted_total,
    );
    drop(log);

    assert_eq!(latest_row_total(&client.chat), compacted_total);
    let compacted_sources = usage_sources(&client.chat);
    assert_eq!(
        compacted_sources.len(),
        3,
        "one usage row per accounted source",
    );
    assert_eq!(&compacted_sources[..2], before_sources.as_slice());
    assert_eq!(
        compacted_sources[2].as_deref(),
        Some(checkpoint_id.as_str()),
        "compaction spend belongs to the checkpoint rather than the assistant",
    );
    assert_eq!(compaction_rows(&client.chat), 1);

    harness.prompt(&session, "after compaction").await;
    let later_frames = client.pump_until_idle().await;
    let later_id = assistant_entry(&later_frames).map(|(_, id)| id);
    let later_usage = stored_messages(&later_frames)
        .into_iter()
        .find_map(|(_, message)| match message.as_stored_wire() {
            Some(aj_models::types::Message::Assistant(response))
                if response.usage.input == later[0] =>
            {
                Some(response.usage.clone())
            }
            _ => None,
        });
    let later_id = later_id.expect("the later assistant has durable identity");
    assert!(later_usage.is_some(), "the later assistant reports usage");
    assert_eq!(latest_row_total(&client.chat), final_total);
    let final_stats = handles.log.lock().await.stats().unwrap();
    assert_eq!(usage_dimensions(&final_stats.usage), final_total);

    let after_sources = usage_sources(&client.chat);
    assert_eq!(after_sources.len(), 4, "one usage row per accounted source");
    assert_eq!(&after_sources[..3], compacted_sources.as_slice());
    assert_eq!(after_sources[3].as_deref(), Some(later_id.as_str()));

    let reattached = client.reattach(&harness.host, older_cursor).await;
    assert_eq!(checkpoint_events(&reattached), live_checkpoint);
    assert_eq!(usage_sources(&client.chat), after_sources);
    assert_eq!(compaction_rows(&client.chat), 1);
    assert_eq!(latest_row_total(&client.chat), final_total);

    let stale_cursor = client.client.cursor().expect("old host cursor");
    harness.host.shutdown().await;
    let revived = harness.revive(Vec::new());
    let replayed = client.reattach(&revived.host, stale_cursor).await;
    assert_eq!(checkpoint_events(&replayed), live_checkpoint);
    assert_eq!(usage_sources(&client.chat), after_sources);
    assert_eq!(compaction_rows(&client.chat), 1);
    assert_eq!(latest_row_total(&client.chat), final_total);
    revived.host.shutdown().await;
}

/// A complete checkpoint in attach backfill is applied once. Fan-out filters
/// its queued durable live duplicate without changing later assistant usage
/// or occupancy when the paced attach releases.
#[tokio::test]
async fn compaction_usage_crosses_the_real_attach_hold_and_release_boundary() {
    fn priced(text: &str, usage: [u64; 4]) -> AssistantMessage {
        let mut message = finalized_text_message(text);
        message.usage.input = usage[0];
        message.usage.output = usage[1];
        message.usage.cache_write = usage[2];
        message.usage.cache_read = usage[3];
        message.usage.total_tokens = usage.into_iter().sum();
        message
    }

    const SENTINEL: &str = "attach-release-sentinel";
    let first = [10, 20, 30, 40];
    let second = [100, 200, 300, 400];
    let summary = [1_000, 2_000, 3_000, 4_000];
    let prefix = [10_000, 20_000, 30_000, 40_000];
    let checkpoint_total = [11_000, 22_000, 33_000, 44_000];
    let later = [10, 1, 5, 70];
    let session_total = [11_120, 22_221, 33_335, 44_510];
    let harness = Harness::new(vec![
        priced("first answer", first),
        priced(&format!("second answer {}", "X".repeat(4_000)), second),
        priced("SUMMARY", summary),
        priced("PREFIX", prefix),
        priced("later answer", later),
    ]);
    harness
        .config
        .lock()
        .expect("config mutex poisoned")
        .compact_keep_recent = 100;
    let session = harness.create().await;
    let mut warm = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "one").await;
    warm.pump_until_idle().await;
    harness.prompt(&session, "two").await;
    warm.pump_until_idle().await;
    harness
        .host
        .command(&session, Command::Compact { instructions: None })
        .await
        .expect("compact on an idle session");
    let compacted = warm.pump_until_idle().await;
    let checkpoint = |frames: &[Frame]| {
        placed(frames)
            .into_iter()
            .find_map(|placed| match &placed.entry.entry {
                aj_session::LogEntryKind::Compaction { usage, .. } => {
                    Some((placed.seq, placed.entry.id.clone(), usage.input))
                }
                _ => None,
            })
    };
    let checkpoint_end = compacted
        .iter()
        .find(|frame| checkpoint(std::slice::from_ref(*frame)).is_some())
        .cloned()
        .expect("the frame of the checkpoint's commit");
    let (checkpoint_seq, checkpoint_id, spent) =
        checkpoint(std::slice::from_ref(&checkpoint_end)).expect("found above");
    assert_eq!(spent, checkpoint_total[0]);

    harness.prompt(&session, "after compaction").await;
    let later_frames = warm.pump_until_idle().await;
    let (later_seq, later_id) =
        assistant_entry(&later_frames).expect("the later assistant has durable identity");

    let mut stream = harness
        .host
        .attach(&[attach_request(&session)])
        .await
        .expect("attach");
    let mut client = SessionClient::new(session.clone());
    let mut chat = ChatState::new(aj_agent::events::AgentSettings {
        context_window: 200_000,
        ..settings()
    });
    let opening = bounded("the attach opening state", stream.recv())
        .await
        .expect("the block opens");
    let epoch = match &opening {
        Frame::State { epoch, .. } => epoch.clone(),
        other => panic!("attach block opened with {other:?}"),
    };
    let _ = client.apply(&mut chat, opening);

    // Reading only the opening frame leaves the capacity-one block producer
    // parked inside its backfill. These offers therefore cross Fanout while
    // this subscriber is still Attaching. `finish_block` must later remove the
    // duplicate complete checkpoint before releasing the sentinel.
    harness
        .host
        .publish_live_frame_for_test(checkpoint_end.clone());
    harness.host.publish_live_frame_for_test(Frame::Event {
        session: session.clone(),
        epoch,
        event: AgentEvent::Notice {
            agent_id: AgentId::Main,
            text: SENTINEL.to_string(),
        }
        .into(),
    });

    let block = frames_until(&mut stream, "caught_up", |frame| {
        matches!(frame, Frame::CaughtUp { .. })
    })
    .await;
    let Some(Frame::CaughtUp {
        last_seq: boundary, ..
    }) = block.last()
    else {
        panic!("the block ends with its caught_up: {block:?}");
    };
    assert!(
        checkpoint_seq <= *boundary,
        "the attach snapshot includes the checkpoint it must de-duplicate",
    );
    assert!(
        later_seq <= *boundary,
        "the same snapshot includes the later assistant pair",
    );
    for frame in &block {
        let _ = client.apply(&mut chat, frame.clone());
    }
    let is_checkpoint = |placed: &aj_session::PlacedEntry| {
        matches!(
            placed.entry.entry,
            aj_session::LogEntryKind::Compaction { .. }
        )
    };
    assert_eq!(
        placed(&block).into_iter().filter(is_checkpoint).count(),
        1,
        "the checkpoint appears once in the block",
    );
    let of_checkpoint = |frames: &[Frame]| {
        let mut entries = placed(frames).into_iter();
        let found = entries.find(|placed| placed.entry.id == checkpoint_id);
        found.map(|placed| placed_json(&placed))
    };
    assert_eq!(
        of_checkpoint(&block).expect("the block carries the checkpoint under its id"),
        of_checkpoint(std::slice::from_ref(&checkpoint_end)).expect("found above"),
        "the block carries the checkpoint as it was committed, usage included",
    );

    let released = frames_until(&mut stream, "the post-caught-up sentinel", |frame| {
        matches!(
            frame,
            Frame::Event { event, .. }
                if matches!(event.known(), Some(AgentEvent::Notice { text, .. }) if text == SENTINEL)
        )
    })
    .await;
    assert!(
        !placed(&released).iter().any(is_checkpoint),
        "finish_block filters the queued duplicate of the commit",
    );
    for frame in released {
        let _ = client.apply(&mut chat, frame);
    }
    assert_eq!(
        latest_row_total(&chat),
        session_total,
        "filtering the duplicate checkpoint preserves the current total",
    );

    let usage_rows: Vec<_> = chat
        .transcript(AgentId::Main)
        .expect("main transcript")
        .entries()
        .iter()
        .filter_map(|entry| match &entry.kind {
            aj_app::chat::EntryKind::RoundUsage(usage) => Some(usage),
            _ => None,
        })
        .collect();
    let checkpoint_rows: Vec<_> = usage_rows
        .iter()
        .filter(|row| row.source_entry.as_deref() == Some(checkpoint_id.as_str()))
        .collect();
    assert_eq!(checkpoint_rows.len(), 1, "one usage row per checkpoint");
    assert_eq!(
        [
            checkpoint_rows[0].usage.turn_input,
            checkpoint_rows[0].usage.turn_output,
            checkpoint_rows[0].usage.turn_cache_write,
            checkpoint_rows[0].usage.turn_cache_read,
        ],
        checkpoint_total,
        "the backfilled checkpoint carries its spend",
    );
    let assistant = usage_rows
        .iter()
        .find(|row| row.source_entry.as_deref() == Some(later_id.as_str()))
        .expect("later assistant usage row");
    assert_eq!(
        [
            assistant.usage.turn_input,
            assistant.usage.turn_output,
            assistant.usage.turn_cache_write,
            assistant.usage.turn_cache_read,
        ],
        later,
        "the later assistant keeps its complete usage delta",
    );
    assert_eq!(
        chat.footers().context_usage(AgentId::Main).tokens,
        Some(later[0] + later[2] + later[3]),
        "checkpoint spend never replaces later assistant occupancy",
    );
    assert_eq!(
        chat.transcript(AgentId::Main)
            .expect("main transcript")
            .entries()
            .iter()
            .filter(|entry| matches!(entry.kind, aj_app::chat::EntryKind::Compaction(_)))
            .count(),
        1,
        "the filtered duplicate does not append a second checkpoint row",
    );
    harness.host.shutdown().await;
}

/// A checkpoint append failure after successful summarization cannot publish or
/// accumulate spend that has no durable owner.
#[tokio::test]
async fn failed_checkpoint_append_leaves_every_usage_surface_unchanged() {
    struct GatedSummaryProvider {
        message: AssistantMessage,
        started: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
        gate_first: std::sync::atomic::AtomicBool,
    }

    impl aj_models::provider::Provider for GatedSummaryProvider {
        fn stream(
            &self,
            _model: &aj_models::registry::ModelInfo,
            _context: &aj_models::types::Context,
            _options: &aj_models::types::StreamOptions,
        ) -> aj_models::streaming::AssistantMessageEventStream {
            panic!("the gated provider is installed only for compaction")
        }

        fn stream_simple(
            &self,
            _model: &aj_models::registry::ModelInfo,
            _context: &aj_models::types::Context,
            _options: &aj_models::types::SimpleStreamOptions,
        ) -> aj_models::streaming::AssistantMessageEventStream {
            let stream = aj_models::streaming::AssistantMessageEventStream::new();
            let producer = stream.clone();
            let message = self.message.clone();
            let started = Arc::clone(&self.started);
            let release = Arc::clone(&self.release);
            let gate = self
                .gate_first
                .swap(false, std::sync::atomic::Ordering::Relaxed);
            tokio::spawn(async move {
                // The fault is installed once the plan is captured. A split
                // prefix may need another inference, not another release.
                if gate {
                    started.notify_one();
                    release.notified().await;
                }
                producer.push(aj_models::streaming::AssistantMessageEvent::Done {
                    reason: aj_models::streaming::DoneReason::Stop,
                    message,
                });
            });
            stream
        }
    }

    fn priced(text: &str, usage: [u64; 4]) -> AssistantMessage {
        let mut message = finalized_text_message(text);
        message.usage.input = usage[0];
        message.usage.output = usage[1];
        message.usage.cache_write = usage[2];
        message.usage.cache_read = usage[3];
        message.usage.total_tokens = usage.into_iter().sum();
        message
    }

    fn durable_usage(log: &SessionLog) -> [u64; 4] {
        let usage = &log.stats().unwrap().usage;
        [
            usage.input,
            usage.output,
            usage.cache_write,
            usage.cache_read,
        ]
    }

    let first = [10, 20, 30, 40];
    let second = [100, 200, 300, 400];
    let before_total = [110, 220, 330, 440];
    let summarizer = [1_000, 2_000, 3_000, 4_000];
    let harness = Harness::new(vec![priced("first", first), priced("second", second)]);
    harness
        .config
        .lock()
        .expect("config mutex poisoned")
        .compact_keep_recent = 10;
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "one").await;
    client.pump_until_idle().await;
    harness
        .prompt(&session, &format!("two {}", "X".repeat(2_000)))
        .await;
    client.pump_until_idle().await;

    assert_eq!(latest_row_total(&client.chat), before_total);
    let handles = harness
        .host
        .local_handles(&session)
        .await
        .expect("live session");
    let original_durable = durable_usage(&*handles.log.lock().await);
    assert_eq!(original_durable, before_total);

    // Gate only the summarizer so the write fault hits the checkpoint, not
    // the branch used to prepare it.
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    handles
        .run_config
        .lock()
        .expect("run config mutex poisoned")
        .main
        .provider = Arc::new(GatedSummaryProvider {
        message: priced("SUMMARY", summarizer),
        started: Arc::clone(&started),
        release: Arc::clone(&release),
        gate_first: std::sync::atomic::AtomicBool::new(true),
    });
    harness
        .host
        .command(&session, Command::Compact { instructions: None })
        .await
        .expect("compact accepted");
    bounded("summarizer start", started.notified()).await;

    let original_stored = harness.stored(&session);
    let original_entries = {
        let mut log = handles.log.lock().await;
        fail_sqlite_commits(&mut log);
        log.len()
    };
    release.notify_one();
    let frames = frames_until(
        &mut client.stream,
        "checkpoint storage error",
        |frame| matches!(frame, Frame::Error { code, .. } if code == "persistence_failed"),
    )
    .await;
    assert!(
        !placed(&frames).iter().any(|placed| matches!(
            placed.entry.entry,
            aj_session::LogEntryKind::Compaction { .. }
        )),
        "an uncommitted checkpoint reached a client",
    );

    for frame in frames {
        let _ = client.client.apply(&mut client.chat, frame);
    }
    {
        let log = handles.log.lock().await;
        assert_eq!(log.len(), original_entries, "failed append changed the log");
        assert_eq!(log.stats().unwrap().compactions, 0);
        assert_eq!(durable_usage(&log), original_durable);
    }
    assert_eq!(harness.stored(&session), original_stored);
    assert_eq!(latest_row_total(&client.chat), before_total);
    harness.host.shutdown().await;
}

/// A blank prompt is refused rather than sent as an empty user message,
/// matching the local submit gesture's refusal.
#[tokio::test]
async fn a_blank_prompt_is_refused() {
    let harness = Harness::new(Vec::new());
    let session = harness.create().await;
    for content in [Vec::new(), vec![UserContent::text("   \n ")]] {
        let err = harness
            .host
            .command(
                &session,
                Command::Prompt {
                    agent: AgentId::Main,
                    content,
                },
            )
            .await
            .expect_err("a blank prompt is refused");
        assert!(matches!(err, HostError::Invalid(_)), "got {err:?}");
    }
    harness.host.shutdown().await;
}

/// Killing a task the registry does not know is a 404; killing a live one
/// is accepted.
#[tokio::test]
async fn killing_a_task_is_accepted_or_a_miss() {
    let harness = Harness::with_provider(scripted(
        vec![
            calling(
                "backgrounding it",
                "call-bash",
                "bash",
                serde_json::json!({"command": "sleep 30", "run_in_background": true,
                                   "description": "sleep"}),
            ),
            finalized_text_message("started it"),
        ],
        0,
        Duration::ZERO,
    ));
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "background something").await;
    client.pump_until_idle().await;

    let err = harness
        .host
        .command(&session, Command::KillTask { task: 999 })
        .await
        .expect_err("unknown tasks are refused");
    assert!(matches!(err, HostError::UnknownTask(_)), "got {err:?}");

    let live = client
        .chat
        .tasks()
        .iter()
        .find(|(_, task)| task.status == aj_agent::tool::TaskStatus::Running)
        .map(|(id, _)| *id)
        .expect("a live task");
    harness
        .host
        .command(&session, Command::KillTask { task: live })
        .await
        .expect("killing a live task is accepted");
    harness.host.shutdown().await;
}

/// A panicked turn task is reaped like any other, so the session goes idle
/// and stays usable. The turn emitted its `AgentStart` and will never emit
/// an `AgentEnd`, so without the reap the agent would read busy forever:
/// every `state` and `list` frame would report working, and the next prompt
/// would queue behind a turn that already died.
#[tokio::test]
async fn a_panicked_turn_leaves_the_session_idle() {
    // An empty script: the scripted provider panics the inference task
    // rather than inventing a reply.
    let harness = Harness::new(Vec::new());
    let session = harness.create().await;
    let mut stream = harness
        .host
        .attach(&[AttachRequest {
            session: session.clone(),
            cursor: None,
        }])
        .await
        .expect("attach");
    frames_until(&mut stream, "caught_up", |frame| {
        matches!(frame, Frame::CaughtUp { .. })
    })
    .await;

    harness.prompt(&session, "hi").await;
    let frames = frames_until(&mut stream, "the panic to surface", |frame| {
        matches!(
            frame,
            Frame::Event { event, .. }
                if matches!(event.known(), Some(AgentEvent::Error { text, .. })
                    if text.contains("panicked"))
        )
    })
    .await;
    assert!(
        !frames.is_empty(),
        "the panic surfaces as an error frame on the session's stream",
    );

    settle(&harness, &session, &mut stream).await;
    let summary = harness
        .host
        .sessions()
        .await
        .expect("sessions")
        .sessions
        .into_iter()
        .find(|entry| entry.id == session)
        .expect("the session is listed");
    assert!(
        !summary.working,
        "the session reports itself idle after the panic",
    );

    // And the next prompt runs a turn instead of queueing behind the dead
    // one.
    harness
        .install_script(&session, vec![finalized_text_message("after the panic")])
        .await;
    harness.prompt(&session, "again").await;
    let frames = until_idle(&mut stream).await;
    assert_eq!(assistant_text(&frames), "after the panic");
    harness.host.shutdown().await;
}

/// The end of a turn that cannot be stored ends the session. The stored
/// turn state is what says whether a sub-agent is busy, so a host that only
/// logged the failure would hold an agent busy that no turn will end. The
/// session opens again from the store, which settles the turn as it settles
/// one a dead host left, and takes work again.
#[tokio::test]
async fn a_turn_end_that_cannot_be_stored_ends_the_session() {
    let harness = Harness::new(vec![finalized_text_message("stored")]);
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "first").await;
    client.pump_until_idle().await;

    // An empty script panics the turn after its prompt is stored, so the
    // turn's end is the host's to store.
    harness.persistence.refuse_sqlite_turn_end_writes(true);
    harness.prompt(&session, "second").await;
    let failed = frames_until(&mut client.stream, "the storage error", |frame| {
        matches!(frame, Frame::Error { .. })
    })
    .await;
    match failed.last() {
        Some(Frame::Error { code, message, .. }) => {
            assert_eq!(code, "persistence_failed");
            assert!(message.contains("the end of a turn"), "{message}");
        }
        other => panic!("expected the storage error frame, got {other:?}"),
    }
    harness.persistence.refuse_sqlite_turn_end_writes(false);
    bounded("the failed owner to let go of the session", async {
        while SessionLock::is_held(&harness.persistence, &session).expect("probe lock") {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;

    // The store still says the turn works, which the next open reads as a
    // turn its host left.
    let mut stream = harness
        .host
        .attach(&[attach_request(&session)])
        .await
        .expect("attach");
    let block = frames_until(&mut stream, "caught_up", |frame| {
        matches!(frame, Frame::CaughtUp { .. })
    })
    .await;
    let opening = block.iter().find_map(|frame| match frame {
        Frame::State {
            working,
            turn_interrupted,
            ..
        } => Some((*working, *turn_interrupted)),
        _ => None,
    });
    assert_eq!(
        opening,
        Some((false, true)),
        "idle, with a turn to continue"
    );
    harness
        .install_script(&session, vec![finalized_text_message("after the failure")])
        .await;
    harness.prompt(&session, "third").await;
    let frames = until_idle(&mut stream).await;
    assert_eq!(assistant_text(&frames), "after the failure");
    harness.host.shutdown().await;
}

/// A failed write of an entry ends the materialization (spec section
/// 4): the attached client receives one `persistence_failed` error and re-asks
/// for the session, the failed owner releases the session lock, and the re-ask
/// opens the session from the store with a fresh log. The failed commit
/// stored nothing, and later work is saved.
///
/// The fault fails the real commit, so this exercises the production path
/// rather than a helper that reports failure without first fusing the shared
/// log.
#[tokio::test]
async fn a_persistence_failure_ends_the_materialization_and_a_reopen_rebuilds_it() {
    let harness = Harness::new(vec![
        finalized_text_message("baseline answer"),
        finalized_text_message("answer after recovery"),
    ]);
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "materialize the baseline").await;
    let first = only(client.pump_until_idle().await, &session);
    assert_eq!(assistant_text(&first), "baseline answer");
    let baseline = harness.stored(&session);

    let handles = harness
        .host
        .local_handles(&session)
        .await
        .expect("live session");
    let fused_log = Arc::clone(&handles.log);
    fail_sqlite_commits(&mut *handles.log.lock().await);
    drop(handles);

    // The prompt is accepted when it is stored, so it is refused.
    let refused = harness
        .host
        .command(&session, prompt("this prompt is not saved"));
    let reason = refused.await.expect_err("not stored").to_string();
    assert!(reason.contains("the prompt could not be saved"), "{reason}");
    let failed = frames_until(&mut client.stream, "the storage error", |frame| {
        matches!(frame, Frame::Error { .. })
    })
    .await;
    let failed = only(failed, &session);
    match failed.last() {
        Some(Frame::Error { code, message, .. }) => {
            assert_eq!(code, "persistence_failed");
            assert!(
                message.starts_with("Saving this session failed:")
                    && message.contains("reopen the session"),
                "actionable storage error: {message}"
            );
        }
        other => panic!("expected the storage error frame, got {other:?}"),
    }
    assert!(
        errors(&failed).is_empty(),
        "the failed turn must not report the same error a second time: {:?}",
        errors(&failed)
    );
    for frame in failed {
        let _ = client.client.apply(&mut client.chat, frame);
    }
    assert!(
        client.client.needs_reattach(),
        "the client re-asks for the session at once"
    );

    bounded("advisory-lock release after the failed owner ends", async {
        while SessionLock::is_held(&harness.persistence, &session).expect("probe lock") {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert_eq!(
        harness.stored(&session),
        baseline,
        "the failed commit stored nothing"
    );

    // The re-ask: the same id rematerializes from the store under the
    // ordinary lock rather than reusing the fused object.
    let mut reopened = Client::attach(&harness.host, &session).await;
    let reopened_handles = harness
        .host
        .local_handles(&session)
        .await
        .expect("rematerialized session");
    assert!(
        !Arc::ptr_eq(&fused_log, &reopened_handles.log),
        "the reconnect must not reuse the fused log"
    );
    drop(reopened_handles);
    assert!(
        SessionLock::is_held(&harness.persistence, &session).expect("probe lock"),
        "the rematerialization holds the ordinary session lock"
    );

    // A later prompt is saved.
    harness.prompt(&session, "run after recovery").await;
    let after = only(until_idle(&mut reopened.stream).await, &session);
    assert_eq!(assistant_text(&after), "answer after recovery");
    let (saved, baseline) = (
        harness.stored(&session),
        baseline.as_array().unwrap().clone(),
    );
    let saved = saved.as_array().unwrap();
    assert!(saved.len() > baseline.len());
    assert_eq!(saved[..baseline.len()], baseline[..]);
    harness.host.shutdown().await;
}

/// A detached task's failed append reaches the owner the same way a
/// foreground turn's does, because the log reports from the fuse itself, and
/// it ends only its own materialization: another session on the host keeps
/// working and its entries are untouched.
#[tokio::test]
async fn a_detached_writers_persistence_failure_ends_only_its_session() {
    let harness = detached_sub_harness();
    let affected = harness.create().await;
    let healthy = harness.create().await;
    harness
        .install_script(
            &healthy,
            vec![
                finalized_text_message("healthy baseline"),
                finalized_text_message("healthy answer"),
            ],
        )
        .await;
    let mut affected_client = Client::attach(&harness.host, &affected).await;
    let mut healthy_client = Client::attach(&harness.host, &healthy).await;
    harness.prompt(&healthy, "write the healthy baseline").await;
    let baseline_frames = only(until_idle(&mut healthy_client.stream).await, &healthy);
    assert_eq!(assistant_text(&baseline_frames), "healthy baseline");
    let healthy_baseline = harness.stored(&healthy);

    // Only scripted providers run here. The commit fault and record
    // comparisons still exercise the real synchronous log I/O.
    tokio::time::pause();
    harness
        .prompt(&affected, "run the detached persistence fault")
        .await;
    bounded("the child to outlive its parent turn", async {
        loop {
            affected_client.drain_into_fold();
            let parent_idle = !affected_client.client.working();
            if parent_idle && running_agent_task(&harness, &affected).await.is_some() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;

    let affected_handles = harness
        .host
        .local_handles(&affected)
        .await
        .expect("affected live session");
    let affected_tasks = affected_handles.task_registry.clone();
    fail_sqlite_commits(&mut *affected_handles.log.lock().await);
    drop(affected_handles);

    let failed = frames_until(&mut affected_client.stream, "the storage error", |frame| {
        matches!(frame, Frame::Error { .. })
    })
    .await;
    let failed = only(failed, &affected);
    match failed.last() {
        Some(Frame::Error { code, message, .. }) => {
            assert_eq!(code, "persistence_failed");
            assert!(
                message.starts_with("Saving this session failed:"),
                "actionable storage error: {message}"
            );
        }
        other => panic!("expected the storage error frame, got {other:?}"),
    }

    bounded("affected task reap and advisory-lock release", async {
        loop {
            let reaped = affected_tasks
                .snapshot()
                .iter()
                .all(|task| task.status != TaskStatus::Running);
            let unlocked = !SessionLock::is_held(&harness.persistence, &affected)
                .expect("probe affected lock");
            if reaped && unlocked {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    let affected_stored = harness.stored(&affected);
    assert_eq!(
        harness.stored(&healthy),
        healthy_baseline,
        "failed-session teardown changed another session's stored entries"
    );

    harness.prompt(&healthy, "keep going").await;
    let healthy_frames = only(until_idle(&mut healthy_client.stream).await, &healthy);
    assert_eq!(assistant_text(&healthy_frames), "healthy answer");
    assert_eq!(
        harness.stored(&affected),
        affected_stored,
        "healthy-session work changed the failed session's stored entries"
    );
    tokio::time::resume();
    harness.host.shutdown().await;
}

/// A first prompt whose save fails is refused: it is acknowledged only
/// once its session is created with it. Nothing is stored, and the session
/// is still there for a prompt that can be saved.
#[tokio::test]
async fn a_first_prompt_that_cannot_be_saved_is_refused_and_stores_nothing() {
    let harness = Harness::new(vec![finalized_text_message("never requested")]);
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    let handles = harness
        .host
        .local_handles(&session)
        .await
        .expect("live session");
    fail_sqlite_commits(&mut *handles.log.lock().await);

    let refused = harness.host.command(&session, prompt("the first prompt"));
    let reason = refused.await.expect_err("the save was refused").to_string();
    assert!(reason.contains("the prompt could not be saved"), "{reason}");
    assert!(!harness.persistence.in_database(&session).unwrap());
    assert_eq!(queued_kind(&handles.journal, AgentId::Main), None);
    {
        let log = handles.log.lock().await;
        assert!(log.is_draft() && log.write_failure().is_none());
    }
    // The turn that was to store the prompt ended without it.
    client.pump_until_idle().await;
    assert!(!client.client.working());
    assert!(!harness.persistence.in_database(&session).unwrap());
    drop(handles);
    harness.host.shutdown().await;
}

// ---------------------------------------------------------------------------
// 10 + 11 + 12 + 13. Attach ordering and convergence
// ---------------------------------------------------------------------------

/// The attach block is `state`, backfill, `caught_up`, contiguous on the
/// stream, and no live durable frame at or below the boundary follows it,
/// even when durable events land while the attach is being served.
#[tokio::test]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: paced streaming on the successful path"
)]
async fn the_attach_block_is_contiguous_and_filters_the_boundary() {
    let harness = Harness::with_provider(scripted(
        vec![
            finalized_text_message("a slowly streamed first answer"),
            finalized_text_message("a slowly streamed second answer"),
        ],
        1,
        Duration::from_millis(10),
    ));
    let session = harness.create().await;
    let mut warm = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "one").await;
    warm.pump_until_idle().await;

    // Attach while the next turn is streaming, so durable events are in
    // flight in the fan-out as the block is served.
    harness.prompt(&session, "two").await;
    let mut stream = harness
        .host
        .attach(&[AttachRequest {
            session: session.clone(),
            cursor: None,
        }])
        .await
        .expect("attach");
    let block = frames_until(&mut stream, "caught_up", |frame| {
        matches!(frame, Frame::CaughtUp { .. })
    })
    .await;

    // Contiguity: exactly one `state` at the front, one `caught_up` at the
    // back, and nothing but event frames in between.
    assert!(matches!(&block[0], Frame::State { .. }), "opens with state");
    let boundary = match block.last().expect("a block") {
        Frame::CaughtUp { last_seq, .. } => *last_seq,
        other => panic!("the block ends with caught_up, got {other:?}"),
    };
    assert!(
        block[1..block.len() - 1]
            .iter()
            .all(|frame| matches!(frame, Frame::Entries { .. } | Frame::Event { .. })),
        "the block is state, entries, caught_up with nothing spliced in",
    );
    assert!(
        durable(&block).iter().all(|(seq, _)| *seq <= boundary),
        "the backfill stops at the boundary",
    );

    // End-to-end shape only. Whether a frame at or below the boundary is
    // actually dropped is decided by the fan-out's own filter, and the unit
    // test over it (`a_live_stream_filters_durable_frames_at_or_below_its_
    // boundary`) is the oracle for that: here the assertion holds trivially
    // whenever nothing below the boundary happened to be in flight.
    let rest = until_idle(&mut stream).await;
    assert!(
        durable(&rest).iter().all(|(seq, _)| *seq > boundary),
        "no live durable frame at or below the boundary is delivered: {:?}",
        durable(&rest),
    );
    harness.host.shutdown().await;
}

/// A commit that lands while a block is being served is not in the block,
/// which was read up to the position noted before it, and follows the
/// block as a frame. So the client is given every entry once: none is
/// missed between the block and what follows it, and none comes twice.
#[tokio::test]
async fn a_commit_that_lands_while_a_block_is_served_reaches_the_client_once() {
    let harness = Harness::new(vec![
        finalized_text_message("one"),
        finalized_text_message("two"),
    ]);
    let session = harness.create().await;
    let mut watching = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "first").await;
    watching.pump_until_idle().await;

    // The block's opening frame is sent once the block is read. Taking
    // only that frame leaves the producer parked on the next one.
    let mut stream = harness
        .host
        .attach(&[attach_request(&session)])
        .await
        .expect("attach");
    let opening = bounded("the opening state", stream.recv())
        .await
        .expect("the block opens");
    assert!(matches!(
        opening,
        Frame::State {
            opens_block: true,
            ..
        }
    ));
    harness.prompt(&session, "second").await;
    watching.pump_until_idle().await;
    let end = watching.client.cursor().expect("a position").seq;

    let mut joined = Client {
        client: SessionClient::new(session.clone()),
        chat: ChatState::new(aj_agent::events::AgentSettings {
            context_window: 200_000,
            ..settings()
        }),
        stream,
        applied: Vec::new(),
    };
    joined.apply(opening);
    let block = joined.apply_block().await;
    let Some(Frame::CaughtUp {
        last_seq: boundary, ..
    }) = block.last()
    else {
        panic!("the block ends with its caught_up: {block:?}");
    };
    let in_block: Vec<u64> = placed(&block).iter().map(|placed| placed.seq).collect();
    assert!(
        !in_block.is_empty() && in_block.iter().all(|seq| seq <= boundary),
        "the block carries the first turn and stops at its position: {in_block:?}",
    );
    assert!(
        *boundary < end,
        "the second turn landed after the block was read"
    );

    // What was committed meanwhile follows the block.
    let mut after = Vec::new();
    bounded("the commits that landed during the attach", async {
        while joined.client.cursor().map(|cursor| cursor.seq) != Some(end) {
            let frame = joined.stream.recv().await.expect("the stream stays open");
            after.extend(placed(std::slice::from_ref(&frame)).iter().map(|p| p.seq));
            joined.apply(frame);
        }
    })
    .await;
    let ended = |frame: &Frame| {
        matches!(frame, Frame::Event { event, .. }
            if matches!(event.known(), Some(AgentEvent::AgentEnd { agent_id: AgentId::Main, .. })))
    };
    for frame in frames_until(&mut joined.stream, "the turn's end", ended).await {
        after.extend(placed(std::slice::from_ref(&frame)).iter().map(|p| p.seq));
        joined.apply(frame);
    }
    assert!(
        after.iter().all(|seq| seq > boundary),
        "an entry of the block came again: {after:?} after {boundary}",
    );
    let given: Vec<u64> = in_block.iter().chain(&after).copied().collect();
    let held: Vec<u64> = placed(&watching.applied).iter().map(|p| p.seq).collect();
    assert_eq!(given, held, "every entry once, in order");
    assert_eq!(
        assistant_rows(&joined.chat, AgentId::Main),
        ["one", "two"],
        "and shows each response once",
    );
    assert_canonical_eq(
        &joined.canonical(),
        &watching.canonical(),
        "a client that attached across a commit",
    );
    harness.host.shutdown().await;
}

/// An entry committed after a stream registers and before its block is
/// read is in the block, and its frame is published to the stream as
/// well. The fan-out drops that frame against the block's last position,
/// so the client is given the entry once.
#[tokio::test]
async fn an_entry_committed_before_a_block_is_read_reaches_the_client_once() {
    let harness = Harness::new(vec![
        finalized_text_message("one"),
        finalized_text_message("two"),
    ]);
    let session = harness.create().await;
    let mut watching = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "first").await;
    watching.pump_until_idle().await;

    // The log is held from before the stream registers until the entry is
    // committed, so the block's read is planned after both.
    let handles = harness.host.local_handles(&session).await.expect("live");
    let mut log = handles.journal.lock().await;
    let request = [attach_request(&session)];
    let stream = bounded("the stream to register", harness.host.attach(&request))
        .await
        .expect("attach");
    let committed = log
        .record(|log| {
            log.append(
                AgentId::Main,
                aj_session::LogEntryKind::ThinkingChange {
                    level: "low".into(),
                },
            )
        })
        .await
        .expect("commit")
        .seq;
    drop(log);

    let mut joined = Client {
        client: SessionClient::new(session.clone()),
        chat: ChatState::new(aj_agent::events::AgentSettings {
            context_window: 200_000,
            ..settings()
        }),
        stream,
        applied: Vec::new(),
    };
    let block = joined.apply_block().await;
    let in_block: Vec<u64> = placed(&block).iter().map(|placed| placed.seq).collect();
    assert!(
        in_block.contains(&committed),
        "the block was read after the commit: {in_block:?} lacks {committed}",
    );

    // A turn follows, so the frame of the commit has been through the
    // fan-out by the time the stream goes quiet.
    harness.prompt(&session, "second").await;
    watching.pump_until_idle().await;
    joined.pump_until_idle().await;
    let given: Vec<u64> = placed(&joined.applied).iter().map(|p| p.seq).collect();
    let held: Vec<u64> = placed(&watching.applied).iter().map(|p| p.seq).collect();
    assert_eq!(given, held, "every entry once, in order");
    assert_canonical_eq(
        &joined.canonical(),
        &watching.canonical(),
        "a client whose block was read after a commit its stream also carried",
    );
    harness.host.shutdown().await;
}

/// A page of earlier history joins what the client holds while the
/// session goes on committing: an entry committed after the client chose
/// where its page ends and before the host planned the read, and a turn
/// committed after the page was read and before the client applied it.
/// The page ends where the client's history starts, so nothing is missed
/// between them and nothing comes twice.
#[tokio::test]
async fn a_history_page_read_while_commits_land_joins_without_gap_or_duplicate() {
    use aj_agent::message::AgentMessage;
    use aj_app::test_support::CanonicalEntry;
    use aj_models::types::{Message, UserMessage};

    let harness = Harness::new(vec![finalized_text_message("live answer")]);
    let mut log = SessionLog::create(&harness.persistence).unwrap();
    for turn in 0..250 {
        for message in [
            Message::User(UserMessage::text(format!("prompt {turn}"))),
            Message::Assistant(finalized_text_message(&format!("answer {turn}"))),
        ] {
            let message = AgentMessage::wire(message);
            let entry = aj_session::LogEntryKind::Message { message };
            log.append(AgentId::Main, entry).unwrap();
        }
    }
    let session = log.session_id().to_string();
    drop(log);

    let main = AgentId::Main;
    let mut paged = Client::attach(&harness.host, &session).await;
    let tail_start = paged.chat.history_start(main);
    assert!(tail_start > 1, "only the tail came");

    // Committed after the client chose `tail_start`, before the page is
    // planned.
    let handles = harness.host.local_handles(&session).await.expect("live");
    handles
        .journal
        .record(|log| {
            log.append(
                AgentId::Main,
                aj_session::LogEntryKind::ThinkingChange {
                    level: "low".into(),
                },
            )
        })
        .await
        .expect("commit");
    let page = harness.host.history(&session, main, tail_start, 150);
    let page = page.await.expect("a page");
    // Committed after the page was read, before it is applied.
    harness.prompt(&session, "live prompt").await;
    paged.pump_until_idle().await;
    assert!(
        paged.client.apply_history(&mut paged.chat, page),
        "the page ends where the client's history starts",
    );
    while paged.chat.history_start(main) > 1 {
        let before = paged.chat.history_start(main);
        let page = harness.host.history(&session, main, before, 150);
        let page = page.await.expect("a page");
        assert!(paged.client.apply_history(&mut paged.chat, page));
    }

    let mut whole = Client::attach(&harness.host, &session).await;
    while whole.chat.history_start(main) > 1 {
        let before = whole.chat.history_start(main);
        let page = harness.host.history(&session, main, before, 4000);
        let page = page.await.expect("a page");
        assert!(whole.client.apply_history(&mut whole.chat, page));
    }
    let users = |client: &Client| {
        let state = client.canonical();
        let users = state.agents[0].entries.iter();
        users
            .filter(|entry| matches!(entry, CanonicalEntry::User { .. }))
            .count()
    };
    assert_eq!(users(&paged), 251, "every prompt once");
    assert_canonical_eq(
        &paged.canonical(),
        &whole.canonical(),
        "a client that paged while the session committed",
    );
    harness.host.shutdown().await;
}

/// A client that was away across a compaction attaches again with the
/// cursor it had before it. Its block continues from the cursor and
/// carries the checkpoint, and the client shows what one that watched the
/// compaction shows.
#[tokio::test]
async fn a_cursor_reattach_across_a_compaction_converges_with_a_client_that_watched() {
    let harness = Harness::new(vec![
        finalized_text_message("first answer"),
        finalized_text_message(&format!("second answer {}", "X".repeat(4_000))),
        finalized_text_message("SUMMARY"),
        finalized_text_message("PREFIX"),
        finalized_text_message("later answer"),
    ]);
    harness
        .config
        .lock()
        .expect("config mutex poisoned")
        .compact_keep_recent = 100;
    let session = harness.create().await;
    let mut watching = Client::attach(&harness.host, &session).await;
    let mut away = Client::attach(&harness.host, &session).await;
    for prompt in ["one", "two"] {
        harness.prompt(&session, prompt).await;
        watching.pump_until_idle().await;
        away.pump_until_idle().await;
    }
    let cursor = away
        .client
        .cursor()
        .expect("a position before the compaction");

    // The client that is away folds none of this.
    harness
        .host
        .command(&session, Command::Compact { instructions: None })
        .await
        .expect("compact on an idle session");
    watching.pump_until_idle().await;
    harness.prompt(&session, "after compaction").await;
    watching.pump_until_idle().await;

    let block = away.reattach(&harness.host, cursor.clone()).await;
    assert!(
        block
            .iter()
            .all(|frame| !matches!(frame, Frame::Entries { start: Some(_), .. })),
        "the block continues from the cursor",
    );
    let given = placed(&block);
    let checkpoints = given.iter().filter(|placed| {
        matches!(
            placed.entry.entry,
            aj_session::LogEntryKind::Compaction { .. }
        )
    });
    assert_eq!(checkpoints.count(), 1, "the block carries the checkpoint");
    assert_canonical_eq(
        &away.canonical(),
        &watching.canonical(),
        "a client that attached again across a compaction",
    );
    harness.host.shutdown().await;
}

/// A cursor at the session's high-water mark is served an empty suffix, and one
/// past it a full backfill: it names a history this host does not have, so it
/// counts as an epoch mismatch. Serving it an empty suffix plus a
/// `caught_up` would silently rewind the client's cursor instead.
#[tokio::test]
async fn a_cursor_past_the_high_water_mark_earns_a_full_backfill() {
    let harness = Harness::new(vec![finalized_text_message("an answer")]);
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "hi").await;
    client.pump_until_idle().await;
    let settled = client.canonical();
    let epoch = client.client.cursor().expect("a committed cursor").epoch;
    // The host's own mark, not the client's cursor: a client holds its last
    // entry back until a trailing event rules one out, so its
    // cursor sits one short of the boundary this test is about. A client may
    // not turn a position it read in the directory into a cursor either, the
    // test is reading ground truth to build the case.
    let mark = harness
        .host
        .sessions()
        .await
        .expect("sessions")
        .sessions
        .iter()
        .find(|entry| entry.id == session)
        .expect("the session")
        .last_seq
        .expect("a live session's row reports its position");
    assert!(mark > 0, "the turn wrote log entries");

    let at_mark = client
        .reattach(
            &harness.host,
            aj_wire::Cursor {
                epoch: epoch.clone(),
                seq: mark,
            },
        )
        .await;
    assert!(
        durable(&at_mark).is_empty(),
        "everything is at or below the cursor: {:?}",
        durable(&at_mark),
    );

    // Seq 0 reads as "nothing durable yet", so it is the cursor
    // whose suffix is the whole log: the oracle for a full backfill.
    let from_the_start = client
        .reattach(
            &harness.host,
            aj_wire::Cursor {
                epoch: epoch.clone(),
                seq: 0,
            },
        )
        .await;
    let beyond = client
        .reattach(
            &harness.host,
            aj_wire::Cursor {
                epoch,
                seq: mark + 1,
            },
        )
        .await;
    assert!(
        !durable(&from_the_start).is_empty(),
        "the turn is in the log, so a full backfill carries it",
    );
    assert_eq!(
        durable(&beyond),
        durable(&from_the_start),
        "a cursor past the mark is served what a cursor at the start is",
    );
    // And re-applying the whole history left the client where it was, which is
    // what makes serving it safe.
    assert_canonical_eq(
        &client.canonical(),
        &settled,
        "a full backfill under the same epoch",
    );
    assert_no_dangling(&client.chat);
    harness.host.shutdown().await;
}

/// An attach whose state moved while it was projecting publishes one more
/// `state` frame behind the block, which is what self-heals the change the
/// block dropped as lossy.
///
/// `working` and `settings` are read before the projection, and a `state` frame
/// published during it is held and dropped, lossy frames being droppable by
/// definition. Without the refresh, a client whose block was served across the
/// change would keep showing the settings the block opened with until something
/// else moved.
///
/// The change has to land inside the span between an attach's status snapshot
/// and its block delivery, and the client decides how long that span is: the
/// block is producer-paced over a capacity-one channel (see the fan-out's module
/// docs), so a client that takes one frame and stops leaves the producer parked
/// inside the block for as long as the test wants. That is why the flip below
/// needs no timing at all, and why the rest of the block still has to arrive
/// after it.
#[tokio::test]
async fn an_attach_refreshes_state_that_moved_while_its_block_was_read() {
    let harness = Harness::new(vec![finalized_text_message("an answer")]);
    let session = harness.create().await;
    // One turn, so the block has more frames than the channel can buffer and a
    // client that stops reading parks its producer.
    let mut warmup = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "hi").await;
    warmup.pump_until_idle().await;
    drop(warmup);

    let mut stream = harness
        .host
        .attach(&[AttachRequest {
            session: session.clone(),
            cursor: None,
        }])
        .await
        .expect("attach");
    let opened = bounded("the block's opening frame", stream.recv())
        .await
        .expect("the stream carries its block");
    let Frame::State { settings, .. } = &opened else {
        panic!("a block opens with its `state` frame, got {opened:?}");
    };
    let opened_with = settings.thinking.clone();

    // Flip to whatever the block did not open with, so the change moves the
    // settings identity a `state` frame carries.
    let high = aj_models::ThinkingConfig::High;
    let level = if opened_with == aj_models::thinking_config_name(Some(&high)) {
        None
    } else {
        Some(high)
    };
    let expected = aj_models::thinking_config_name(level.as_ref()).to_string();
    assert_ne!(expected, opened_with, "the flip has to move the settings");
    harness
        .host
        .command(
            &session,
            Command::Settings(SettingsChange {
                agent: AgentId::Main,
                persist: PersistAction::None,
                axis: SettingsAxis::Thinking(level),
            }),
        )
        .await
        .expect("thinking change");

    // The producer is still inside the block, so its tail is still to come, and
    // nothing in it can carry the change: those frames were projected before it.
    let block = frames_until(&mut stream, "the rest of the attach block", |frame| {
        matches!(frame, Frame::CaughtUp { .. })
    })
    .await;
    assert_eq!(
        states(&block, &expected),
        0,
        "the block cannot carry a change made after its projection: {block:?}",
    );

    // The refresh is what carries it, behind the block.
    let behind = frames_until(&mut stream, "the refreshed state frame", |frame| {
        matches!(frame, Frame::State { .. })
    })
    .await;
    let refreshed = behind.last().expect("the frame the wait stopped on");
    match refreshed {
        Frame::State { settings, .. } => assert_eq!(
            settings.thinking, expected,
            "the state frame behind the block reports the settings the block \
             opened with",
        ),
        other => panic!("expected a `state` frame, got {other:?}"),
    }
    harness.host.shutdown().await;
}

/// How many `state` frames in `frames` report `thinking`.
fn states(frames: &[Frame], thinking: &str) -> usize {
    frames
        .iter()
        .filter(
            |frame| matches!(frame, Frame::State { settings, .. } if settings.thinking == thinking),
        )
        .count()
}

/// A client that attaches mid-turn converges on the same state as one that
/// was attached from the start. This is the phase-1 shape of the
/// equivalence harness.
#[tokio::test]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: paced streaming on the successful path"
)]
async fn attaching_mid_turn_converges_with_a_client_attached_all_along() {
    let harness = Harness::with_provider(scripted(
        vec![
            calling(
                "let me check the list",
                "call-1",
                "get_goal",
                serde_json::json!({}),
            ),
            finalized_text_message("a slowly streamed answer about nothing"),
        ],
        1,
        Duration::from_millis(10),
    ));
    let session = harness.create().await;
    let mut all_along = Client::attach(&harness.host, &session).await;

    harness.prompt(&session, "check the goal").await;
    // Let the turn get going, then join it mid-flight.
    frames_until(&mut all_along.stream, "the tool call to finish", |frame| {
        matches!(
            frame,
            Frame::Event { event, .. }
                if matches!(event.known(), Some(AgentEvent::ToolExecutionEnd { .. }))
        )
    })
    .await
    .into_iter()
    .for_each(|frame| {
        let _ = all_along.client.apply(&mut all_along.chat, frame);
    });
    let mut joiner = Client::attach(&harness.host, &session).await;

    all_along.pump_until_idle().await;
    joiner.pump_until_idle().await;

    assert_canonical_eq(
        &joiner.canonical(),
        &all_along.canonical(),
        "a mid-turn joiner converges",
    );
    assert_no_dangling(&joiner.chat);
    assert_eq!(
        main_tools(&joiner.canonical()),
        vec!["get_goal".to_string()],
        "the compared state is a whole turn, tool cell included",
    );
    harness.host.shutdown().await;
}

/// Attaching while a sub-agent runs leaves its bracket open: no
/// force-closed box, no spurious conclusion. Once the sub finishes both
/// clients converge.
#[tokio::test]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: paced streaming on the successful path"
)]
async fn attaching_mid_sub_run_leaves_the_bracket_open() {
    let harness = Harness::with_provider(scripted(sub_agent_turn(), 1, Duration::from_millis(20)));
    let session = harness.create().await;
    let mut all_along = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "delegate it").await;

    // Join once the sub-agent's first message is durable, so its spawn
    // root is in the log and its run is still live.
    frames_until(&mut all_along.stream, "the sub-agent to start", |frame| {
        matches!(
            frame,
            Frame::Event { event, .. }
                if matches!(event.known(), Some(AgentEvent::AgentStart { agent_id: AgentId::Sub(1), .. }))
        )
    })
    .await
    .into_iter()
    .for_each(|frame| {
        let _ = all_along.client.apply(&mut all_along.chat, frame);
    });
    let mut joiner = Client::attach(&harness.host, &session).await;

    let joined = sub_box(&joiner.canonical(), 1);
    assert_eq!(
        joined.0,
        aj_app::chat::SubAgentStatus::Running,
        "the projection left the live sub's bracket open",
    );
    assert!(!joined.1, "and did not freeze its runtime clock");

    all_along.pump_until_idle().await;
    joiner.pump_until_idle().await;
    assert_canonical_eq(
        &joiner.canonical(),
        &all_along.canonical(),
        "the sub-run converges once it finishes",
    );
    harness.host.shutdown().await;
}

/// A client attaching while a sub-agent runs receives the opening half of
/// the bracket repair: the block synthesizes an untagged `AgentStart(Sub n)`
/// for the live run, before `caught_up`, so the joiner's lifecycle set
/// matches a continuously attached client's the moment the attach flips
/// live. Without it the footer's agent count, the picker, the spinner, and
/// every busy-gated gesture read the inherited sub as idle.
#[tokio::test]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: paced streaming on the successful path"
)]
async fn an_attach_block_opens_the_bracket_of_a_live_sub() {
    let harness = Harness::with_provider(scripted(sub_agent_turn(), 1, Duration::from_millis(20)));
    let session = harness.create().await;
    let mut all_along = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "delegate it").await;

    // Join once the sub-agent's first message is durable, so its spawn
    // root is in the log and its run is still live.
    frames_until(&mut all_along.stream, "the sub-agent to start", |frame| {
        matches!(
            frame,
            Frame::Event { event, .. }
                if matches!(event.known(), Some(AgentEvent::AgentStart { agent_id: AgentId::Sub(1), .. }))
        )
    })
    .await
    .into_iter()
    .for_each(|frame| {
        let _ = all_along.client.apply(&mut all_along.chat, frame);
    });

    // Raw attach so the block's frames themselves are assertable.
    let mut stream = harness
        .host
        .attach(&[AttachRequest {
            session: session.to_string(),
            cursor: None,
        }])
        .await
        .expect("attach");
    let frames = frames_until(&mut stream, "caught_up", |frame| {
        matches!(frame, Frame::CaughtUp { .. })
    })
    .await;

    // Collected up to and including `caught_up`, so presence in `frames`
    // is itself the ordering guarantee: a bracket emitted after
    // `caught_up` never enters the block and fails the expect below as
    // missing (verified by mutation, moving the synthesis after the
    // `caught_up` send reddens exactly that expect).
    let running = frames.iter().find_map(|frame| match frame {
        Frame::State {
            opens_block: true,
            sub_agents,
            ..
        } => Some(sub_agents.running.clone()),
        _ => None,
    });
    assert_eq!(
        running,
        Some(vec![1]),
        "the block's opening state names the live sub"
    );

    // And the fold turns it into the mark every reader derives from.
    let mut joiner = SessionClient::new(session.to_string());
    let mut chat = ChatState::new(aj_agent::events::AgentSettings {
        context_window: 200_000,
        ..settings()
    });
    for frame in frames {
        let _ = joiner.apply(&mut chat, frame);
    }
    assert!(
        joiner.lifecycle().is_running(AgentId::Sub(1)),
        "the joiner reads the inherited sub as running",
    );
    harness.host.shutdown().await;
}

/// A backfill served the instant a sub-agent's spawn root lands must not
/// conclude it.
///
/// The log names a run as soon as its spawn root is appended, which is
/// several bus emits before the host consumes the `AgentStart` that reports
/// it running. A host that tracked the live set directly would therefore
/// lag the log in exactly that window, and the projection would force-close
/// a bracket the sub is still writing into: the client renders a concluded
/// box with a fabricated report for a live sub-agent.
///
/// The window opens once per run and only briefly, so this attaches in a
/// tight loop from the moment of the prompt. A block may carry the run's
/// recorded end, which is an entry of the log and so the truth. What it
/// may not carry is a conclusion the host made up. The oracle for that is
/// stream order: the fan-out publishes to every subscriber under one lock,
/// so a run whose real conclusion has not reached the warm client by the
/// time a block has been written was still live when that block was written.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: paced streaming on the successful path"
)]
async fn attaching_as_a_sub_agent_spawns_never_concludes_it() {
    let harness =
        Harness::with_provider(scripted(background_sub_turn(), 1, Duration::from_millis(5)));
    let session = harness.create().await;
    let mut warm = harness
        .host
        .attach(&[AttachRequest {
            session: session.clone(),
            cursor: None,
        }])
        .await
        .expect("attach");
    frames_until(&mut warm, "caught_up", |frame| {
        matches!(frame, Frame::CaughtUp { .. })
    })
    .await;

    let concludes_a_sub = |frames: &[Frame]| {
        let turn_ended = events(frames).iter().any(|event| {
            matches!(
                event,
                AgentEvent::AgentEnd {
                    agent_id: AgentId::Sub(_),
                    ..
                }
            )
        });
        let run_ended = placed(frames).iter().any(|placed| {
            matches!(
                placed.entry.entry,
                aj_session::LogEntryKind::SubAgentEnd { .. }
            )
        });
        turn_ended || run_ended
    };

    harness.prompt(&session, "kick it off").await;
    let mut really_ended = false;
    let mut attempts = 0;
    let deadline = tokio::time::Instant::now() + DEADLINE;
    while !really_ended {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the sub-agent run never concluded, after {attempts} attaches",
        );
        attempts += 1;
        let mut joiner = harness
            .host
            .attach(&[AttachRequest {
                session: session.clone(),
                cursor: None,
            }])
            .await
            .expect("attach");
        let block = frames_until(&mut joiner, "caught_up", |frame| {
            matches!(frame, Frame::CaughtUp { .. })
        })
        .await;
        let (recorded, made_up): (Vec<Frame>, Vec<Frame>) = block
            .iter()
            .cloned()
            .partition(|frame| frame.durable_seq().is_some());
        let concluded = concludes_a_sub(&made_up);
        // Drained after the block, so anything the fan-out published
        // before it is already here.
        really_ended |= concludes_a_sub(&drained(&mut warm)) || concludes_a_sub(&recorded);
        assert!(
            !concluded || really_ended,
            "attempt {attempts} concluded a sub-agent whose run was still live, \
             block events: {:?}",
            events(&block).iter().map(event_kind).collect::<Vec<_>>(),
        );
    }
    harness.host.shutdown().await;
}

/// A cursor inside a running sub-agent's run: the block carries the run's
/// entries after the cursor, the run's box stays open, and the client
/// converges with one that never re-attached.
///
/// The spawn entry sits at the cursor, so the block does not carry it. The
/// client holds it from before, and the box keeps the task, background flag
/// and settings that entry gave it.
#[tokio::test]
async fn attaching_with_a_cursor_inside_a_live_sub_run_keeps_its_box_open() {
    use aj_models::provider::Provider;
    use aj_models::streaming::AssistantMessageEventStream;

    struct HeldInference {
        source: AssistantMessageEventStream,
        output: AssistantMessageEventStream,
    }
    impl Drop for HeldInference {
        fn drop(&mut self) {
            // A failed assertion must not strand the inference consumer.
            self.output.end();
        }
    }
    struct HeldChild {
        parent: Arc<ScriptedProvider>,
        child: Arc<ScriptedProvider>,
        held: StdMutex<Option<tokio::sync::oneshot::Sender<HeldInference>>>,
    }
    impl Provider for HeldChild {
        fn stream(
            &self,
            model: &aj_models::registry::ModelInfo,
            context: &aj_models::types::Context,
            options: &aj_models::types::StreamOptions,
        ) -> AssistantMessageEventStream {
            let child = matches!(context.messages.first(),
                Some(aj_models::types::Message::User(user))
                    if user.content.iter().any(|content| matches!(content,
                        UserContent::Text(text) if text.text == "look into it")));
            if !child {
                return self.parent.stream(model, context, options);
            }
            let output = AssistantMessageEventStream::new();
            let held = HeldInference {
                source: self.child.stream(model, context, options),
                output: output.clone(),
            };
            assert!(
                self.held
                    .lock()
                    .unwrap()
                    .take()
                    .expect("one child inference")
                    .send(held)
                    .is_ok(),
                "the test owns the child's release"
            );
            output
        }
        fn stream_simple(
            &self,
            model: &aj_models::registry::ModelInfo,
            context: &aj_models::types::Context,
            options: &aj_models::types::SimpleStreamOptions,
        ) -> AssistantMessageEventStream {
            self.stream(model, context, &options.base)
        }
    }

    // Separate scripts make the answers independent of parent/child scheduling.
    // Hold the generated child stream until the reattach has been inspected.
    let parent = scripted(
        vec![
            calling(
                "kicking that off",
                "call-bg",
                "agent",
                serde_json::json!({"task": "look into it", "run_in_background": true}),
            ),
            finalized_text_message(
                "meanwhile, here is a long answer streamed one character at a time",
            ),
            finalized_text_message("noted, thanks"),
        ],
        1,
        Duration::ZERO,
    );
    let (held, received) = tokio::sync::oneshot::channel();
    let mut run = snapshot(Arc::clone(&parent));
    run.main.provider = Arc::new(HeldChild {
        parent,
        child: scripted(
            vec![finalized_text_message(
                "and the background sub-agent reporting back at similar length",
            )],
            1,
            Duration::ZERO,
        ),
        held: StdMutex::new(Some(held)),
    });
    let harness = Harness::with_run_config(run, Vec::new(), None, None);
    let session = harness.create().await;
    let mut all_along = Client::attach(&harness.host, &session).await;
    let mut rewinding = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "kick it off").await;

    // The child's first durable entry: its run is under way, so the spawn
    // root is below the cursor and the suffix carries entries of the run.
    let sub_started = |frame: &Frame| {
        let stored = stored(frame);
        stored.iter().any(|(agent, _)| *agent == AgentId::Sub(1))
    };
    let mut spawn_root = None;
    for client in [&mut all_along, &mut rewinding] {
        let frames = frames_until(&mut client.stream, "the child's first entry", sub_started).await;
        spawn_root = Some(spawn_root_seq(&frames));
        for frame in &frames {
            let _ = client.client.apply(&mut client.chat, frame.clone());
        }
    }
    let mut child = bounded("the held child inference", received)
        .await
        .expect("child reached its gate");
    let spawn_root = spawn_root.expect("both clients saw the spawn");
    let epoch = rewinding.client.cursor().expect("a committed cursor").epoch;

    let block = rewinding
        .reattach(
            &harness.host,
            aj_wire::Cursor {
                epoch,
                seq: spawn_root,
            },
        )
        .await;

    // The client holds the run's start, which sits at its cursor. So the
    // block carries what the run did since and neither its start nor an
    // end, and the client goes on showing the run it has.
    let of_run: Vec<_> = placed(&block)
        .into_iter()
        .filter(|placed| placed.entry.agent_id == Some(1))
        .collect();
    assert!(!of_run.is_empty(), "the block carries the run's entries");
    assert!(
        of_run.iter().all(|placed| placed.entry.entry.is_work()
            && !matches!(
                placed.entry.entry,
                aj_session::LogEntryKind::SubAgentSpawn { .. }
                    | aj_session::LogEntryKind::SubAgentEnd { .. }
            )),
        "a block from the spawn root carries only what follows it",
    );
    assert_eq!(
        sub_box(&rewinding.canonical(), 1).0,
        aj_app::chat::SubAgentStatus::Running,
        "so the client keeps rendering a running box",
    );

    // Terminal generation precedes the drain, so every generated event is
    // forwarded, including the final report. No provider pacing is needed.
    let report = bounded("the generated child report", child.source.result()).await;
    assert_eq!(report.stop_reason, aj_models::types::StopReason::Stop);
    for event in child.source.drain_ready() {
        child.output.push(event);
    }
    drop(child);

    for client in [&mut rewinding, &mut all_along] {
        let frames = settle(&harness, &session, &mut client.stream).await;
        for frame in &frames {
            let _ = client.client.apply(&mut client.chat, frame.clone());
        }
    }

    assert_canonical_eq(
        &rewinding.canonical(),
        &all_along.canonical(),
        "a cursor inside a live run converges once the run ends",
    );
    assert_no_dangling(&rewinding.chat);
    harness.host.shutdown().await;
}

/// The position of the entry in `frames` that starts a sub-agent's run.
fn spawn_root_seq(frames: &[Frame]) -> u64 {
    placed(frames)
        .into_iter()
        .find_map(|placed| {
            matches!(
                placed.entry.entry,
                aj_session::LogEntryKind::SubAgentSpawn { .. }
            )
            .then_some(placed.seq)
        })
        .expect("the entry that starts a sub-agent's run")
}

/// A prompt to a sub-agent whose run ended is a side exchange: nothing of
/// it reaches the parent, so the box in the parent's transcript keeps
/// standing for the delegated run. A client that attaches or re-attaches
/// during such a turn sees the sub-agent busy and the box as it was, and
/// converges with one that was attached all along.
#[tokio::test]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: paced streaming on the successful path"
)]
async fn a_prompt_to_a_finished_sub_agent_leaves_its_box_as_it_was() {
    let mut script = sub_agent_turn();
    script.push(finalized_text_message(
        "still here, and taking my time about it",
    ));
    let harness = Harness::with_provider(scripted(script, 1, Duration::from_millis(20)));
    let session = harness.create().await;
    let mut all_along = Client::attach(&harness.host, &session).await;
    let mut rewinding = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "delegate it").await;
    for client in [&mut all_along, &mut rewinding] {
        client.pump_until_idle().await;
    }
    let delegated = |client: &Client| {
        let state = client.canonical();
        (sub_box(&state, 1).0, sub_report(&state, 1))
    };
    let first = delegated(&all_along);
    assert_eq!(first.0, aj_app::chat::SubAgentStatus::Done);
    assert_eq!(first.1.as_deref(), Some("the sub found nothing"));

    // The command returns once the driver has accepted it, so the turn is
    // recorded as driven by the time the attaches below are served.
    harness
        .host
        .command(
            &session,
            Command::Prompt {
                agent: AgentId::Sub(1),
                content: vec![UserContent::text("keep going")],
            },
        )
        .await
        .expect("a retained sub-agent can be prompted again");

    // One client comes back with its cursor at the end of the run, one
    // attaches with nothing.
    let cursor = rewinding.client.cursor().expect("a committed cursor");
    rewinding.reattach(&harness.host, cursor).await;
    let mut fresh = Client::attach(&harness.host, &session).await;
    for client in [&rewinding, &fresh] {
        assert_eq!(delegated(client), first, "the box is as the run left it");
        assert!(
            client.client.lifecycle().is_running(AgentId::Sub(1)),
            "and the sub-agent reads as busy",
        );
    }

    // A sub-agent's turn does not move `working`, so each client is pumped
    // to where it was told both that the turn ended and that the sub-agent
    // no longer runs. The turn's end is stored before it is announced, so
    // the `state` that says so may come before the turn's last entry. The
    // `agent_end` comes after it.
    for client in [&mut rewinding, &mut fresh, &mut all_along] {
        let (mut ended, mut idle) = (false, false);
        let frames = frames_until(&mut client.stream, "the sub-agent's turn to end", |frame| {
            match frame {
                Frame::Event { event, .. } => {
                    ended |= matches!(event.known(),
                        Some(AgentEvent::AgentEnd { agent_id, .. }) if *agent_id == AgentId::Sub(1));
                }
                Frame::State { sub_agents, .. } => idle = !sub_agents.running.contains(&1),
                _ => {}
            }
            ended && idle
        })
        .await;
        for frame in &frames {
            let _ = client.client.apply(&mut client.chat, frame.clone());
        }
        assert_eq!(
            delegated(client),
            first,
            "the side exchange changed nothing"
        );
    }
    for client in [&rewinding, &fresh] {
        assert_canonical_eq(
            &client.canonical(),
            &all_along.canonical(),
            "an attach during the turn converges once it ends",
        );
        assert_no_dangling(&client.chat);
    }
    harness.host.shutdown().await;
}

/// A resumed session's sub-agent boxes are still concluded: nothing runs at
/// materialization, so every run the log names has finished, which is what
/// the host seeds its record of finished runs with.
#[tokio::test]
async fn a_resumed_session_concludes_the_sub_agents_on_disk() {
    let harness = Harness::new(sub_agent_turn());
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "delegate it").await;
    client.pump_until_idle().await;
    assert_ne!(
        sub_box(&client.canonical(), 1).0,
        aj_app::chat::SubAgentStatus::Running,
        "the live run concluded",
    );
    drop(client);
    harness.host.shutdown().await;

    let revived = harness.revive(Vec::new());
    let joiner = Client::attach(&revived.host, &session).await;
    assert_ne!(
        sub_box(&joiner.canonical(), 1).0,
        aj_app::chat::SubAgentStatus::Running,
        "a run that is only on disk is concluded, not left spinning",
    );
    drop(joiner);
    revived.host.shutdown().await;
}

/// A client that stops draining is evicted rather than buffered without
/// bound, and the ordinary re-attach with its cursor puts it back where a
/// client that never stalled would be.
///
/// The recovery is the interesting half, so the cursor it offers is a real
/// one: the client applied a whole turn first, so the re-attach serves an
/// incremental suffix onto retained state and has to quiesce and re-apply
/// idempotently rather than rebuild.
///
/// The bound is what makes eviction reachable at all: the same rule at 256
/// frames needs 256 frames to hit.
#[tokio::test]
async fn a_slow_client_is_evicted_and_recovers_through_its_cursor() {
    let harness = Harness::with_live_capacity(Vec::new(), 4);
    let session = harness.create().await;
    harness
        .install_script(&session, vec![finalized_text_message("the first answer")])
        .await;

    // The first turn runs with nobody attached, so the client below picks it
    // up through its attach block. An attach block is producer-paced, so
    // reading one cannot trip the bound.
    harness.prompt(&session, "hi").await;
    settled(&harness, &session, 2).await;

    let mut stalled = Client::attach(&harness.host, &session).await;
    let cursor = stalled
        .client
        .cursor()
        .expect("the block committed a cursor");
    assert!(cursor.seq >= 2, "the cursor is a real position: {cursor:?}");

    // From here the client reads nothing.
    harness
        .install_script(&session, vec![finalized_text_message("the second answer")])
        .await;
    harness.prompt(&session, "again").await;
    settled(&harness, &session, cursor.seq + 2).await;

    // The second turn produced more undroppable frames than the bound holds,
    // so the stalled client's stream was closed. It hands back nothing,
    // because an eviction cancels the stream rather than draining it.
    let leftover = bounded("the stalled stream to close", async {
        let mut seen = 0;
        while stalled.stream.recv().await.is_some() {
            seen += 1;
        }
        seen
    })
    .await;
    assert_eq!(leftover, 0, "an evicted stream stops handing frames back");

    // Recovery is the ordinary re-attach, on the client that kept its state:
    // the suffix lands on the first turn it already applied.
    stalled.reattach(&harness.host, cursor).await;
    let fresh = Client::attach(&harness.host, &session).await;

    assert_eq!(
        assistant_rows(&stalled.chat, AgentId::Main),
        vec![
            "the first answer".to_string(),
            "the second answer".to_string()
        ],
        "the suffix carried the turn the eviction cut off, onto the one it had",
    );
    assert_canonical_eq(
        &stalled.canonical(),
        &fresh.canonical(),
        "an evicted client that re-attached with its cursor",
    );
    harness.host.shutdown().await;
}

/// Wait for `session` to be idle with at least `last_seq` durable entries,
/// watched off the host's directory rather than off a stream.
///
/// A second reader would be racing whatever bound the test set.
async fn settled(harness: &Harness, session: &str, last_seq: u64) {
    bounded("the turn to land and settle", async {
        loop {
            let row = summary(&harness.host, session).await.expect("listed");
            if !row.working && row.last_seq.unwrap_or(0) >= last_seq {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
}

// ---------------------------------------------------------------------------
// 14. List frames
// ---------------------------------------------------------------------------

/// Observe a pending refresh and any duplicate tail over three publisher
/// windows, reading concurrently so queue replacement cannot hide duplicates.
///
/// Call only after attach/commands or the terminal idle frame have completed,
/// with no turn or external I/O still in flight. The publisher reads in-memory
/// rows, so these windows can use Tokio time. This does not advance the host's
/// real idle-grace clock or fence unrelated transient deliveries.
async fn list_publisher_windows(stream: &mut Attachment) -> Vec<Frame> {
    tokio::time::pause();
    let mut frames = Vec::new();
    let _ = tokio::time::timeout(LIST_WINDOW * 3, async {
        loop {
            frames.push(
                stream
                    .recv()
                    .await
                    .expect("the publisher observer stays open"),
            );
        }
    })
    .await;
    tokio::time::resume();
    frames
}

/// `list` frames carry the whole directory with per-session status, and a
/// busy turn does not produce one frame per event.
///
/// The frame count says nothing about the coalescing tick. A streaming turn's
/// events leave the directory payload untouched between durable appends, so
/// what holds the count down here is the unchanged-payload rule. The tick's
/// own contract is
/// [`distinct_directories_inside_one_window_reach_a_client_as_one_frame`].
#[tokio::test]
async fn list_frames_carry_the_directory_and_not_one_per_event() {
    let harness = Harness::with_provider(scripted(
        vec![finalized_text_message(
            "a long answer streamed one character at a time so the event count is high",
        )],
        1,
        Duration::from_millis(1),
    ));
    let session = harness.create().await;
    let mut stream = harness
        .host
        .attach(&[AttachRequest {
            session: session.clone(),
            cursor: None,
        }])
        .await
        .expect("attach");
    frames_until(&mut stream, "caught_up", |frame| {
        matches!(frame, Frame::CaughtUp { .. })
    })
    .await;

    harness.prompt(&session, "hi").await;
    let mut frames = until_idle(&mut stream).await;
    frames.extend(list_publisher_windows(&mut stream).await);

    let lists: Vec<&Frame> = frames
        .iter()
        .filter(|frame| matches!(frame, Frame::List { .. }))
        .collect();
    let event_count = events(&frames).len();
    assert!(
        event_count > 20,
        "the turn was chatty: {event_count} events"
    );
    assert!(!lists.is_empty(), "the directory was published");
    assert!(
        lists.len() <= 8,
        "{} list frames for {event_count} events is not debounced",
        lists.len(),
    );

    let last = lists.last().expect("a list frame");
    let Frame::List { sessions, .. } = last else {
        unreachable!("filtered above")
    };
    let summary = sessions
        .iter()
        .find(|entry| entry.id == session)
        .expect("the live session is listed");
    assert!(summary.live);
    assert!(!summary.working, "the turn has settled");
    assert!(
        summary.last_seq.is_some_and(|seq| seq > 0),
        "a live row reports the position the host holds",
    );
    harness.host.shutdown().await;
}

/// A streaming reply between durable appends leaves every row field where it
/// was, so its deltas do not wake the list publisher at all, let alone send a
/// frame.
#[tokio::test]
async fn streaming_deltas_alone_do_not_wake_the_list_publisher() {
    let harness = Harness::with_provider(scripted(
        vec![finalized_text_message(
            &"streamed one character at a time ".repeat(3),
        )],
        1,
        Duration::from_millis(15),
    ));
    let session = harness.create().await;
    let mut stream = harness
        .host
        .attach(&[AttachRequest {
            session: session.clone(),
            cursor: None,
        }])
        .await
        .expect("attach");
    frames_until(&mut stream, "caught_up", |frame| {
        matches!(frame, Frame::CaughtUp { .. })
    })
    .await;

    harness.prompt(&session, "hi").await;
    frames_until(&mut stream, "the reply to start streaming", |frame| {
        matches!(
            frame,
            Frame::Event { event, .. }
                if matches!(event.known(), Some(AgentEvent::MessageUpdate { .. }))
        )
    })
    .await;
    // The first update establishes the delta-only phase. No external I/O is
    // needed until the reply ends, so its pacing and publisher windows can
    // advance together. Drain the prompt's durable appends and busy flip first.
    tokio::time::pause();
    let settle = tokio::time::Instant::now() + LIST_WINDOW * 3;
    while let Ok(Some(_)) = tokio::time::timeout_at(settle, stream.recv()).await {}
    let before = harness.host.list_builds();
    assert!(
        before > 0,
        "the prompt woke the publisher before measurement"
    );
    let window = tokio::time::Instant::now() + LIST_WINDOW * 2;
    let mut measured = Vec::new();
    while let Ok(Some(frame)) = tokio::time::timeout_at(window, stream.recv()).await {
        measured.push(frame);
    }
    let after = harness.host.list_builds();

    let updates = events(&measured)
        .iter()
        .filter(|event| matches!(event, AgentEvent::MessageUpdate { .. }))
        .count();
    let durable = !placed(&measured).is_empty();
    assert!(
        updates >= 5 && !durable,
        "the measured window must hold streaming deltas and no durable event, \
         or it measures nothing: {updates} updates, durable {durable}",
    );
    assert_eq!(
        after - before,
        0,
        "{updates} streaming deltas woke the list publisher",
    );
    until_idle(&mut stream).await;
    tokio::time::resume();
    harness.host.shutdown().await;
}

/// How many labels [`distinct_directories_inside_one_window_reach_a_client_as_one_frame`]
/// sets, one directory change each.
///
/// Enough that a publisher chasing every change could not stay under the
/// frame bound, few enough that the paced burst still fits inside one window.
const RELABELS: usize = 24;

/// How long the burst waits between labels.
///
/// A directory does not change faster than the work that changes it, so the
/// burst is paced rather than tight. The pace is also what makes the tick
/// visible at all: a publisher without one needs a moment per change to run,
/// and a tight loop starves it into coalescing by accident.
const RELABEL_STEP: Duration = Duration::from_millis(5);

/// Directory states that differ from one another, arriving inside one
/// coalescing window, reach a reading client as a single `list` frame
/// carrying the last of them.
///
/// This is the coalescing tick's own contract and nothing else's. Every label
/// below is distinct, so every directory the publisher composes is a payload
/// this client has not seen and the unchanged-payload rule turns none of them
/// away. Relabelling is the cheapest change that moves a row: it appends no
/// log entry and publishes no `state` frame, so the burst costs two syscalls
/// and a channel round trip per label rather than a model.
///
/// The client has to be reading while the burst runs, which is why the burst
/// is on a task of its own. A queued `list` frame is superseded in place by
/// the next one, so a client that only drains at the end sees one frame
/// whatever the publisher did, and the tick would be unobservable.
///
/// Once attach has completed, commands on this live session do their metadata
/// writes synchronously. Only the burst's pacing and publisher timers remain,
/// so virtual time can drive them without racing external I/O. The burst must
/// span far fewer windows than labels or the frame bound proves nothing.
#[tokio::test]
async fn distinct_directories_inside_one_window_reach_a_client_as_one_frame() {
    let harness = Harness::new(Vec::new());
    let session = harness.create().await;
    let mut stream = harness
        .host
        .attach(&[attach_request(&session)])
        .await
        .expect("attach");
    frames_until(&mut stream, "caught_up", |frame| {
        matches!(frame, Frame::CaughtUp { .. })
    })
    .await;
    // Creating and attaching marked the directory dirty. Let the publisher
    // finish with that and park, so the burst opens a window of its own
    // instead of landing in the tail of one already running.
    list_publisher_windows(&mut stream).await;
    tokio::time::pause();

    let host = harness.host.clone();
    let id = session.clone();
    let burst = tokio::spawn(async move {
        let start = tokio::time::Instant::now();
        for index in 0..RELABELS {
            host.command(
                &id,
                Command::Tag {
                    tag: Some(format!("label-{index}")),
                },
            )
            .await
            .expect("the label is accepted");
            tokio::time::sleep(RELABEL_STEP).await;
        }
        start.elapsed()
    });

    let last = format!("label-{}", RELABELS - 1);
    let mut frames = frames_until(&mut stream, "the last label to be published", |frame| {
        matches!(frame, Frame::List { sessions, .. }
            if sessions
                .iter()
                .any(|row| row.id == session && row.tag.as_deref() == Some(last.as_str())))
    })
    .await;
    let burst = bounded("the relabelling to finish", burst)
        .await
        .expect("the relabelling task");
    tokio::time::resume();
    frames.extend(list_publisher_windows(&mut stream).await);

    let labels: Vec<Option<String>> = directories(&frames)
        .iter()
        .map(|rows| {
            rows.iter()
                .find(|row| row.id == session)
                .and_then(|row| row.tag.clone())
        })
        .collect();

    let windows = usize::try_from(burst.as_millis() / LIST_WINDOW.as_millis())
        .expect("a burst of at most a few hundred windows");
    // One frame per window the burst spanned, one for the window that carries
    // its tail, and one for a boundary landing between two labels.
    let allowed = windows + 2;
    // Keep the fixture discriminating: too many windows would permit one
    // frame per label even without coalescing.
    assert!(
        allowed * 2 <= RELABELS,
        "setting {RELABELS} labels took {burst:?}, which spans {windows} \
         coalescing windows and allows {allowed} frames: the burst cannot \
         distinguish a coalesced publisher from an uncoalesced one",
    );
    assert!(
        labels.len() <= allowed,
        "{} list frames for {RELABELS} directory changes made in {burst:?}: \
         a client is being sent a frame per change rather than one per \
         coalescing window, and these are the labels it got: {labels:?}",
        labels.len(),
    );
    assert_eq!(
        labels.last(),
        Some(&Some(last)),
        "the frame that survives the window reports the directory as it stands \
         at the end of the window, not as it stood when the tick woke: \
         {labels:?}",
    );
    harness.host.shutdown().await;
}

/// Write a log straight into the store, the way a sibling process in the same
/// working directory would. Returns its session id.
fn sibling_log(harness: &Harness, id: &str) -> String {
    let sessions_dir = harness.persistence.sessions_dir().to_path_buf();
    std::fs::create_dir_all(&sessions_dir).expect("sessions dir");
    let entry = serde_json::json!({
        "id": "00000000",
        "timestamp": "2024-01-01T00:00:00Z",
        "thread": "meta",
        "type": "system_prompt",
        "text": "x",
    });
    std::fs::write(
        sessions_dir.join(format!("{id}.jsonl")),
        format!("{entry}\n"),
    )
    .expect("write a sibling's log");
    id.to_string()
}

/// The directories carried by the `list` frames among `frames`, each checked
/// for the present-iff-live invariant (see [`assert_rows_well_formed`]).
fn directories(frames: &[Frame]) -> Vec<Vec<SessionSummary>> {
    frames
        .iter()
        .filter_map(|frame| match frame {
            Frame::List { sessions, .. } => {
                assert_rows_well_formed(sessions);
                Some(sessions.clone())
            }
            _ => None,
        })
        .collect()
}

/// The refresh path performs no filesystem work at all: every
/// directory read the host does is attributable to an enumeration point, and a
/// streaming turn's durable appends and busy transitions are not one.
#[tokio::test]
async fn a_turns_refreshes_never_read_the_directory() {
    let harness = Harness::with_provider(scripted(
        vec![finalized_text_message(
            "a long answer streamed one character at a time so the event count is high",
        )],
        1,
        Duration::from_millis(1),
    ));
    let session = harness.create().await;
    let mut stream = harness
        .host
        .attach(&[AttachRequest {
            session: session.clone(),
            cursor: None,
        }])
        .await
        .expect("attach");
    frames_until(&mut stream, "caught_up", |frame| {
        matches!(frame, Frame::CaughtUp { .. })
    })
    .await;

    let before = harness.host.store_listings();
    harness.prompt(&session, "hi").await;
    let mut frames = until_idle(&mut stream).await;
    frames.extend(list_publisher_windows(&mut stream).await);

    let event_count = events(&frames).len();
    assert!(
        event_count > 20,
        "the turn was chatty: {event_count} events"
    );
    assert!(
        !directories(&frames).is_empty(),
        "and the directory was published while it ran",
    );
    assert_eq!(
        harness.host.store_listings(),
        before,
        "{event_count} events' worth of refreshes read the directory",
    );
    harness.host.shutdown().await;
}

/// A session a sibling process leaves in the store appears at the next
/// enumeration point and not before. The host is the single writer of its
/// working directory, so a sibling's session is a conflict to
/// surface when asked, not a workload to poll for.
#[tokio::test]
async fn a_siblings_session_appears_at_the_next_enumeration_point() {
    let harness = Harness::new(vec![finalized_text_message("hi back")]);
    let session = harness.create().await;
    let mut stream = harness
        .host
        .attach(&[AttachRequest {
            session: session.clone(),
            cursor: None,
        }])
        .await
        .expect("attach");
    frames_until(&mut stream, "caught_up", |frame| {
        matches!(frame, Frame::CaughtUp { .. })
    })
    .await;

    let sibling = sibling_log(&harness, "2020-01-01-00-00-00-999");
    // A turn's worth of refreshes, none of which may go looking.
    harness.prompt(&session, "hi").await;
    let mut frames = until_idle(&mut stream).await;
    frames.extend(list_publisher_windows(&mut stream).await);
    let published = directories(&frames);
    assert!(!published.is_empty(), "the directory was published");
    assert!(
        published
            .iter()
            .all(|directory| !directory.iter().any(|entry| entry.id == sibling)),
        "a refresh went to the store: {published:?}",
    );

    // An explicit listing is an enumeration point, and what it finds reaches
    // the next published frame.
    assert!(
        harness
            .host
            .sessions()
            .await
            .expect("listed")
            .sessions
            .iter()
            .any(|entry| entry.id == sibling),
        "the listing found the sibling's log",
    );
    tokio::time::pause();
    frames_until(&mut stream, "the sibling to be published", |frame| {
        matches!(frame, Frame::List { sessions, .. }
            if sessions.iter().any(|entry| entry.id == sibling))
    })
    .await;
    tokio::time::resume();
    drop(stream);
    harness.host.shutdown().await;
}

/// A session is attachable as soon as its log is in the store, whether or not
/// any enumeration has picked it up. Membership is answered off the store, so
/// the rows a refresh serves never gate an attach.
#[tokio::test]
async fn a_siblings_session_is_attachable_before_it_is_listed() {
    let harness = Harness::new(vec![finalized_text_message("resumed")]);
    let sibling = sibling_log(&harness, "2020-01-01-00-00-00-997");
    let mut stream = harness
        .host
        .attach(&[AttachRequest {
            session: sibling.clone(),
            cursor: None,
        }])
        .await
        .expect("a log in the store is attachable");
    frames_until(&mut stream, "caught_up", |frame| {
        matches!(frame, Frame::CaughtUp { .. })
    })
    .await;
    drop(stream);
    harness.host.shutdown().await;
}

/// A fresh stream is an enumeration point too, so a client connecting to a
/// long-running host sees what the store holds now rather than what it held
/// when the host started.
#[tokio::test]
async fn a_fresh_stream_enumerates_the_store() {
    let harness = Harness::new(Vec::new());
    let session = harness.create().await;
    let mut watching = harness.host.attach(&[]).await.expect("directory observer");
    list_publisher_windows(&mut watching).await;
    assert!(harness.host.list_builds() > 0, "the create was refreshed");
    let sibling = sibling_log(&harness, "2020-01-01-00-00-00-998");
    assert!(
        harness
            .host
            .published_directory()
            .await
            .sessions
            .iter()
            .all(|row| row.id != sibling),
        "the sibling is not yet known to the publisher",
    );

    let mut stream = harness
        .host
        .attach(&[AttachRequest {
            session: session.clone(),
            cursor: None,
        }])
        .await
        .expect("attach");
    frames_until(&mut stream, "the sibling to be published", |frame| {
        matches!(frame, Frame::List { sessions, .. }
            if sessions.iter().any(|entry| entry.id == sibling))
    })
    .await;
    drop(stream);
    harness.host.shutdown().await;
}

/// A stream that takes no `list` frames shows no directory, so opening it
/// does not read the store's listing. Its sessions are served all the same.
#[tokio::test]
async fn a_stream_without_list_frames_does_not_enumerate_the_store() {
    let harness = Harness::new(Vec::new());
    let session = harness.create().await;
    let listings = harness.host.store_listings();

    let mut stream = harness
        .host
        .attach_with(
            &[AttachRequest {
                session: session.clone(),
                cursor: None,
            }],
            aj_app::host::ListFrames::Omitted,
        )
        .await
        .expect("attach");
    let frames = frames_until(&mut stream, "caught_up", |frame| {
        matches!(frame, Frame::CaughtUp { .. })
    })
    .await;
    assert!(
        frames.iter().any(|frame| matches!(frame,
            Frame::State { session: served, opens_block: true, .. } if *served == session)),
        "the session's block is served",
    );
    assert!(
        !frames
            .iter()
            .any(|frame| matches!(frame, Frame::List { .. })),
        "and no directory",
    );
    assert_eq!(harness.host.store_listings(), listings);

    let mut listed = harness.host.attach(&[]).await.expect("a directory stream");
    frames_until(&mut listed, "a directory", |frame| {
        matches!(frame, Frame::List { .. })
    })
    .await;
    assert_eq!(
        harness.host.store_listings(),
        listings + 1,
        "a stream that takes `list` frames reads it once",
    );
    drop((stream, listed));
    harness.host.shutdown().await;
}

/// The host's own structural changes reach the directory without an
/// enumeration: it knows what it just did, and the answer is already in memory.
#[tokio::test]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: 200ms idle-retention windows"
)]
async fn the_hosts_own_changes_need_no_enumeration() {
    let harness = Harness::with_idle_grace(vec![finalized_text_message("recorded")], IDLE_GRACE);
    let first = harness.create().await;
    let mut stream = harness
        .host
        .attach(&[AttachRequest {
            session: first.clone(),
            cursor: None,
        }])
        .await
        .expect("attach");
    frames_until(&mut stream, "caught_up", |frame| {
        matches!(frame, Frame::CaughtUp { .. })
    })
    .await;

    let before = harness.host.store_listings();
    let created = harness.host.create().await.expect("create");
    frames_until(&mut stream, "the new session to be published", |frame| {
        matches!(frame, Frame::List { sessions, .. }
            if sessions.iter().any(|entry| entry.id == created && entry.live))
    })
    .await;

    // And the same session going the other way. Watched on the stream rather
    // than by polling the host, since a listing is an enumeration point and
    // would be counted below.
    harness.prompt(&created, "hi").await;
    let frames = frames_until(&mut stream, "the release to be published", |frame| {
        matches!(frame, Frame::List { sessions, .. }
            if sessions.iter().any(|entry| entry.id == created && !entry.live))
    })
    .await;
    let released = directories(&frames)
        .pop()
        .expect("the frame that reported the release")
        .into_iter()
        .find(|entry| entry.id == created)
        .expect("the released session's row");
    assert_eq!(released.last_seq, None, "a cold row carries no position",);
    assert_eq!(
        harness.host.store_listings(),
        before,
        "a create and a release read the directory",
    );
    drop(stream);
    harness.host.shutdown().await;
}

/// Refreshes of identical rows do not repeat a directory already delivered.
/// Reapplying a tag wakes the real publisher without changing any row field,
/// so the build counter distinguishes suppression from a publisher that never
/// ran. A subsequent turn must still publish its changed durable position.
#[tokio::test]
async fn an_unchanged_directory_is_not_published_again() {
    let harness = Harness::new(vec![
        finalized_text_message("a recorded answer"),
        finalized_text_message("and a second answer"),
    ]);
    let session = harness.create().await;
    let mut stream = harness
        .host
        .attach(&[attach_request(&session)])
        .await
        .expect("attach");
    frames_until(&mut stream, "caught_up", |frame| {
        matches!(frame, Frame::CaughtUp { .. })
    })
    .await;

    harness.prompt(&session, "hi").await;
    let mut frames = until_idle(&mut stream).await;
    frames.extend(list_publisher_windows(&mut stream).await);
    let published = directories(&frames);
    let settled = published.last().expect("the idle directory was published");
    let row = settled
        .iter()
        .find(|entry| entry.id == session)
        .expect("the session's row");
    assert!(!row.working);
    assert!(row.last_seq.is_some_and(|seq| seq > 0));
    let mark = row.last_seq;
    for pair in published.windows(2) {
        assert_ne!(pair[0], pair[1], "the same directory was published twice");
    }

    for _ in 0..3 {
        let before = harness.host.list_builds();
        harness
            .host
            .command(&session, Command::Tag { tag: None })
            .await
            .expect("reapply the same tag");
        assert_eq!(
            &harness.host.published_directory().await.sessions,
            settled,
            "the refresh must have genuinely unchanged rows",
        );
        let frames = list_publisher_windows(&mut stream).await;
        assert!(
            harness.host.list_builds() > before,
            "the publisher must actually compose the unchanged rows"
        );
        assert!(
            directories(&frames).is_empty(),
            "an unchanged directory was published again: {frames:?}"
        );
    }

    harness.prompt(&session, "again").await;
    let mut frames = until_idle(&mut stream).await;
    frames.extend(list_publisher_windows(&mut stream).await);
    assert!(
        directories(&frames)
            .last()
            .expect("the changed directory was published")
            .iter()
            .any(|entry| entry.id == session && !entry.working && entry.last_seq > mark)
    );
    drop(stream);
    harness.host.shutdown().await;
}

/// A host that is shutting down publishes no directory. Its session map is
/// drained before its drivers are joined, so a frame composed in between would
/// report every live session from whatever the store last knew about it,
/// dropping its position and walking its stamp backwards on the last
/// directory a client ever sees.
#[tokio::test]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: 600ms list-publisher settling windows"
)]
async fn a_shutting_down_host_publishes_no_directory() {
    let harness = Harness::with_idle_grace(
        vec![
            finalized_text_message("punctuation"),
            finalized_text_message("and more of it"),
        ],
        IDLE_GRACE,
    );
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "punctuate").await;
    client.pump_until_idle().await;
    drop(client);
    // Released, so the store has a row for it, and then taken up again and
    // worked past that row: the cold row is now stale by two turns.
    let stale = until_released(&harness.host, &session).await;
    assert_eq!(stale.last_seq, None, "a cold row carries no position");
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "more").await;
    client.pump_until_idle().await;
    let live = summary(&harness.host, &session).await.expect("listed");
    assert!(
        live.last_activity > stale.last_activity,
        "the second turn moved the session past the row it left behind",
    );
    let live_seq = live.last_seq.expect("a live row reports its position");

    // Holding the log stalls this session's teardown, which is what holds the
    // window open: the map is drained by then, and the fan-out is still open.
    let handles = harness.host.local_handles(&session).await.expect("handles");
    let held = handles.log.lock().await;
    // A create marks the directory dirty, so a refresh is due inside the
    // window rather than before it.
    let other = harness.host.create().await.expect("create");
    let host = harness.host.clone();
    let shutting = tokio::spawn(async move { host.shutdown().await });
    tokio::time::sleep(LIST_SETTLE).await;
    drop(held);
    shutting.await.expect("shutdown");

    for directory in directories(&drained(&mut client.stream)) {
        let row = directory
            .iter()
            .find(|entry| entry.id == session)
            .expect("the session is in every directory it publishes");
        assert!(
            row.live
                && row.last_seq.is_some_and(|seq| seq >= live_seq)
                && row.last_activity >= live.last_activity,
            "a directory published during shutdown reported {row:?}, \
             a row may not go backwards",
        );
    }
    drop(other);
}

/// A resumed session needs the full sidebar inventory before the first refresh,
/// including cold sessions that were not attached. Attaching another client
/// must not bypass the refresh cadence for clients already watching.
#[tokio::test]
async fn attach_serves_its_initial_directory_without_waiting_for_a_refresh() {
    let original = Harness::new(vec![
        finalized_text_message("recorded first session"),
        finalized_text_message("recorded second session"),
    ]);
    let session = original.create().await;
    let cold = original.create().await;
    for id in [&session, &cold] {
        let mut client = Client::attach(&original.host, id).await;
        original.prompt(id, "record this session").await;
        client.pump_until_idle().await;
    }
    original.host.shutdown().await;
    let harness = original.revive_with_timing(Vec::new(), None, Duration::from_secs(3600));
    let stored = harness.host.sessions().await.expect("persisted inventory");
    assert_eq!(stored.sessions.len(), 2);
    assert!(stored.sessions.iter().all(|row| !row.live));
    let mut resumed = harness
        .host
        .attach(&[AttachRequest {
            session: session.clone(),
            cursor: None,
        }])
        .await
        .expect("resume");
    frames_until(&mut resumed, "caught_up", |frame| {
        assert!(
            !matches!(frame, Frame::Error { .. }),
            "resume refused: {frame:?}"
        );
        matches!(frame, Frame::CaughtUp { .. })
    })
    .await;
    let frames = frames_until(&mut resumed, "the initial directory", |frame| {
        matches!(frame, Frame::List { .. })
    })
    .await;
    let lists = directories(&frames);
    assert_eq!(lists.len(), 1);
    let rows = &lists[0];
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().any(|row| row.id == session && row.live));
    assert!(rows.iter().any(|row| row.id == cold && !row.live));
    assert_eq!(harness.host.list_builds(), 0, "no refresh tick fired");
    assert!(directories(&drained(&mut resumed)).is_empty());

    let added = harness.create().await;
    let mut fresh = harness
        .host
        .attach(&[])
        .await
        .expect("directory-only attach");
    let frames = frames_until(&mut fresh, "the new client's directory", |frame| {
        matches!(frame, Frame::List { sessions, .. }
            if sessions.iter().any(|row| row.id == added))
    })
    .await;
    assert_eq!(directories(&frames)[0].len(), 3);
    assert_eq!(harness.host.list_builds(), 0, "no refresh tick fired");
    assert!(
        directories(&drained(&mut resumed)).is_empty(),
        "the existing client still waits for its coalesced update",
    );
    drop(fresh);
    drop(resumed);
    harness.host.shutdown().await;
}

/// Suppression compares against what subscribers have already been sent, so a
/// client attaching to a host whose directory has not moved in hours is still
/// served a snapshot. Nothing else on the stream carries one.
#[tokio::test]
async fn a_new_subscriber_is_served_a_directory_the_others_already_have() {
    let harness = Harness::new(vec![finalized_text_message("recorded")]);
    let session = harness.create().await;
    let mut settled = harness
        .host
        .attach(&[AttachRequest {
            session: session.clone(),
            cursor: None,
        }])
        .await
        .expect("attach");
    frames_until(&mut settled, "caught_up", |frame| {
        matches!(frame, Frame::CaughtUp { .. })
    })
    .await;
    frames_until(&mut settled, "the first client's directory", |frame| {
        matches!(frame, Frame::List { sessions, .. }
            if sessions.iter().any(|entry| entry.id == session))
    })
    .await;
    assert!(directories(&list_publisher_windows(&mut settled).await).is_empty());

    let mut fresh = harness
        .host
        .attach(&[AttachRequest {
            session: session.clone(),
            cursor: None,
        }])
        .await
        .expect("attach");
    frames_until(&mut fresh, "the fresh stream's first directory", |frame| {
        matches!(frame, Frame::List { sessions, .. }
            if sessions.iter().any(|entry| entry.id == session))
    })
    .await;
    drop(fresh);
    drop(settled);
    harness.host.shutdown().await;
}

/// A `list` frame's status fields are what the sidebar's glyphs and the
/// client-side "needs attention" derivation hang on, so each one
/// is asserted away from its default: a turn in flight, a last-activity stamp
/// that moved, and a durable position.
#[tokio::test]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: paced streaming on the successful path"
)]
async fn list_frames_report_a_working_session() {
    let harness = Harness::with_provider(scripted(
        vec![finalized_text_message(
            "an answer streamed one character at a time, long enough that the \
             directory tick fires several times while the turn runs",
        )],
        1,
        Duration::from_millis(10),
    ));
    let session = harness.create().await;
    let mut stream = harness
        .host
        .attach(&[AttachRequest {
            session: session.clone(),
            cursor: None,
        }])
        .await
        .expect("attach");
    frames_until(&mut stream, "caught_up", |frame| {
        matches!(frame, Frame::CaughtUp { .. })
    })
    .await;

    let before = chrono::Utc::now();
    harness.prompt(&session, "now answer at length").await;

    // The turn keeps events flowing, so the directory tick keeps publishing
    // while it runs.
    let frames = frames_until(&mut stream, "a list frame for the busy session", |frame| {
        matches!(frame, Frame::List { sessions, .. }
            if sessions.iter().any(|entry| entry.id == session
                && entry.live
                && entry.working))
    })
    .await;
    let summary = frames
        .iter()
        .rev()
        .find_map(|frame| match frame {
            Frame::List { sessions, .. } => {
                sessions.iter().find(|entry| entry.id == session).cloned()
            }
            _ => None,
        })
        .expect("filtered above");
    assert!(
        summary.last_activity >= before,
        "the turn's appends moved the last-activity stamp: {summary:?}",
    );
    assert!(
        summary.last_seq.is_some_and(|seq| seq > 0),
        "and its durable position",
    );

    until_idle(&mut stream).await;
    harness.host.shutdown().await;
}

/// Materializing a session publishes a `list` frame saying it is live.
///
/// Without one, every other client's directory keeps reporting the session
/// as on-disk only until it happens to emit an event, and an
/// attached-but-idle session emits none.
#[tokio::test]
async fn a_materialization_publishes_the_directory() {
    let harness = Harness::new(vec![finalized_text_message("on the record")]);
    let dormant = harness.create().await;
    let mut client = Client::attach(&harness.host, &dormant).await;
    harness.prompt(&dormant, "hi").await;
    client.pump_until_idle().await;
    drop(client);
    harness.host.shutdown().await;

    // A fresh host over the same store: `dormant` is on disk only, and
    // `watching` carries the stream that has to learn about it.
    let revived = harness.revive(Vec::new());
    let watching = revived.create().await;
    let mut stream = revived
        .host
        .attach(&[AttachRequest {
            session: watching.clone(),
            cursor: None,
        }])
        .await
        .expect("attach");
    frames_until(&mut stream, "caught_up", |frame| {
        matches!(frame, Frame::CaughtUp { .. })
    })
    .await;
    let listed = |frames: &[Frame], live: bool| {
        frames.iter().any(|frame| match frame {
            Frame::List { sessions, .. } => sessions
                .iter()
                .any(|entry| entry.id == dormant && entry.live == live),
            _ => false,
        })
    };
    // Wait out the directory changes creating `watching` earned, so the
    // frame asserted on below can only have come from materializing
    // `dormant`.
    let settled = frames_until(&mut stream, "the directory to settle", |frame| {
        matches!(frame, Frame::List { sessions, .. }
            if sessions.iter().any(|entry| entry.id == dormant && !entry.live))
    })
    .await;
    assert!(listed(&settled, false), "filtered above");
    assert!(
        list_publisher_windows(&mut stream)
            .await
            .iter()
            .all(|frame| !matches!(frame, Frame::List { .. })),
        "no directory change is still pending",
    );

    // Attaching it is what makes it live, and nothing about it will ever
    // reach the stream on its own: it runs no turn.
    let attached = revived
        .host
        .attach(&[AttachRequest {
            session: dormant.clone(),
            cursor: None,
        }])
        .await
        .expect("attach the dormant session");
    tokio::time::pause();
    let frames = frames_until(&mut stream, "the directory to report it live", |frame| {
        matches!(frame, Frame::List { sessions, .. }
            if sessions.iter().any(|entry| entry.id == dormant && entry.live))
    })
    .await;
    tokio::time::resume();
    assert!(listed(&frames, true), "filtered above");

    drop(attached);
    revived.host.shutdown().await;
}

// ---------------------------------------------------------------------------
// 14b. Tags
// ---------------------------------------------------------------------------

/// A session with one finished turn, which is what stores it. The harness
/// needs a scripted reply for the turn.
async fn stored_session(harness: &Harness) -> String {
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "hi").await;
    client.pump_until_idle().await;
    assert!(harness.persistence.in_database(&session).expect("look up"));
    session
}

/// The label a session's row carries, or `None` when the host names no such
/// session.
async fn tag_of(host: &SessionHost, session: &str) -> Option<String> {
    summary(host, session).await.and_then(|row| row.tag)
}

/// Setting a tag puts it on the session's row and on the stream, and clearing
/// it takes it off both. It is display metadata, so this is the only place it
/// shows: no log entry, no `state` frame.
#[tokio::test]
async fn a_tag_reaches_the_row_and_the_directory() {
    let harness = Harness::new(vec![finalized_text_message("stored")]);
    let session = stored_session(&harness).await;
    let mut stream = harness
        .host
        .attach(&[AttachRequest {
            session: session.clone(),
            cursor: None,
        }])
        .await
        .expect("attach");
    frames_until(&mut stream, "caught_up", |frame| {
        matches!(frame, Frame::CaughtUp { .. })
    })
    .await;
    assert_eq!(tag_of(&harness.host, &session).await, None);
    // Past the debounce of everything above, so a directory frame from here on
    // can only be one the tag earned.
    list_publisher_windows(&mut stream).await;

    harness
        .host
        .command(
            &session,
            Command::Tag {
                tag: Some("fix-auth".to_string()),
            },
        )
        .await
        .expect("the tag is accepted");
    tokio::time::pause();
    frames_until(&mut stream, "the label to be published", |frame| {
        matches!(frame, Frame::List { sessions, .. }
        if sessions.iter().any(|entry| {
            entry.id == session && entry.tag.as_deref() == Some("fix-auth")
        }))
    })
    .await;
    tokio::time::resume();
    assert_eq!(
        tag_of(&harness.host, &session).await.as_deref(),
        Some("fix-auth"),
        "and the row a fresh listing builds carries it too",
    );
    assert_eq!(
        harness
            .persistence
            .read_tag(&session)
            .expect("the metadata reads"),
        Some("fix-auth".to_string()),
        "the label is in the store, where another host would find it",
    );

    list_publisher_windows(&mut stream).await;
    harness
        .host
        .command(&session, Command::Tag { tag: None })
        .await
        .expect("clearing is accepted");
    tokio::time::pause();
    frames_until(&mut stream, "the label to be dropped", |frame| {
        matches!(frame, Frame::List { sessions, .. }
            if sessions.iter().any(|entry| entry.id == session && entry.tag.is_none()))
    })
    .await;
    tokio::time::resume();
    assert_eq!(tag_of(&harness.host, &session).await, None);
    assert_eq!(
        harness
            .persistence
            .read_tag(&session)
            .expect("the metadata reads"),
        None,
        "clearing removes the stored label",
    );

    drop(stream);
    harness.host.shutdown().await;
}

/// A session created with a label wears it from its first row, so a client
/// that creates and lists never sees the session unlabelled.
#[tokio::test]
async fn a_session_can_be_created_already_tagged() {
    let harness = Harness::new(vec![finalized_text_message("hi back")]);
    let session = harness
        .host
        .create_with(
            None,
            Some(vec![UserContent::text("hi")]),
            // Padded, because the store keeps the trimmed label.
            Some("  spike  ".to_string()),
            None,
        )
        .await
        .expect("create with a tag");
    assert_eq!(
        tag_of(&harness.host, &session).await.as_deref(),
        Some("spike"),
    );
    harness.host.shutdown().await;
}

/// A release carries the label into the cold row, so the liveness flip does
/// not blank it. The row is published without an enumeration, so
/// the driver's own answer is the only one available at that moment, and it is
/// also the only current one: the label may have been set since the last scan.
#[tokio::test]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: 200ms idle-retention windows"
)]
async fn a_released_session_keeps_its_label_without_an_enumeration() {
    let harness = Harness::with_idle_grace(vec![finalized_text_message("recorded")], IDLE_GRACE);
    // Attached throughout, so this one is never released and the stream stays
    // open to watch the other one go.
    let watching = harness.create().await;
    let mut stream = harness
        .host
        .attach(&[AttachRequest {
            session: watching.clone(),
            cursor: None,
        }])
        .await
        .expect("attach");
    frames_until(&mut stream, "caught_up", |frame| {
        matches!(frame, Frame::CaughtUp { .. })
    })
    .await;

    let session = harness.host.create().await.expect("create");
    // Punctuated, so the log has a file for the release to hand back.
    harness.prompt(&session, "hi").await;
    harness
        .host
        .command(
            &session,
            Command::Tag {
                tag: Some("fix-auth".to_string()),
            },
        )
        .await
        .expect("the tag is accepted");
    let listings = harness.host.store_listings();
    let lock_directory_reads = harness.host.store_lock_directory_reads();

    let frames = frames_until(&mut stream, "the release to be published", |frame| {
        matches!(frame, Frame::List { sessions, .. }
            if sessions.iter().any(|entry| entry.id == session && !entry.live))
    })
    .await;
    let released = directories(&frames)
        .pop()
        .expect("the frame that reported the release")
        .into_iter()
        .find(|entry| entry.id == session)
        .expect("the released session's row");
    assert_eq!(
        released.tag.as_deref(),
        Some("fix-auth"),
        "the cold row kept the label the driver held",
    );
    assert_eq!(
        harness.host.store_listings(),
        listings,
        "release publication does not read the store's listing, which is \
         where an enumeration gets its labels",
    );
    assert_eq!(
        harness.host.store_lock_directory_reads(),
        lock_directory_reads,
        "release publication does not enumerate locks",
    );

    drop(stream);
    harness.host.shutdown().await;
}

/// A label outlives the host that set it: it is in the store, so a host that
/// starts over the same directory finds it at its startup enumeration and
/// keeps it when it materializes the session.
#[tokio::test]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: 200ms idle-retention windows"
)]
async fn a_tag_survives_a_restart() {
    let harness = Harness::with_idle_grace(vec![finalized_text_message("recorded")], IDLE_GRACE);
    let session = harness.create().await;
    harness.prompt(&session, "hi").await;
    harness
        .host
        .command(
            &session,
            Command::Tag {
                tag: Some("fix-auth".to_string()),
            },
        )
        .await
        .expect("the tag is accepted");
    until_released(&harness.host, &session).await;
    harness.host.shutdown().await;

    let revived = harness.revive(Vec::new());
    assert_eq!(
        tag_of(&revived.host, &session).await.as_deref(),
        Some("fix-auth"),
        "a host that starts over the store finds the label on disk",
    );

    // And materializing the session keeps it: a live row answers from the
    // host's memory, which is seeded from stored metadata.
    let row = summary(&revived.host, &session).await;
    assert!(row.is_some_and(|row| !row.live), "cold to begin with");
    revived
        .host
        .local_handles(&session)
        .await
        .expect("materialize the session");
    let live = summary(&revived.host, &session)
        .await
        .expect("the session is listed");
    assert!(live.live, "materialized");
    assert_eq!(
        live.tag.as_deref(),
        Some("fix-auth"),
        "and it did not lose its label on the way to being live",
    );
    revived.host.shutdown().await;
}

/// Importing a JSONL session reads its sidecars. One the host cannot read for
/// a moment refuses the open rather than importing the session without its
/// label, which nothing could put back afterwards.
#[tokio::test]
async fn an_unreadable_sidecar_refuses_the_import_rather_than_losing_the_label() {
    let mut harness = Harness::new(vec![finalized_text_message("recorded")]);
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "hi").await;
    client.pump_until_idle().await;
    harness
        .host
        .command(
            &session,
            Command::Tag {
                tag: Some("fix-auth".to_string()),
            },
        )
        .await
        .expect("the tag is accepted");
    harness.host.shutdown().await;
    harness.demote_to_jsonl(&session);

    // Unreadable, as a permission blip or an EMFILE makes it.
    let sidecar = harness
        .persistence
        .sessions_dir()
        .join("meta")
        .join(format!("{session}.tag"));
    let mode = std::fs::metadata(&sidecar)
        .expect("the sidecar")
        .permissions();
    std::fs::set_permissions(
        &sidecar,
        std::os::unix::fs::PermissionsExt::from_mode(0o000),
    )
    .expect("drop the read bit");
    if std::fs::File::open(&sidecar).is_ok() {
        // Root ignores the permission bits, so there is nothing to prove here.
        return;
    }
    let revived = harness.revive(Vec::new());
    assert!(
        revived.host.local_handles(&session).await.is_err(),
        "the open is refused while the label cannot be read",
    );
    assert!(!revived.persistence.in_database(&session).unwrap());

    std::fs::set_permissions(&sidecar, mode).expect("restore the mode");
    revived
        .host
        .local_handles(&session)
        .await
        .expect("materialize");
    let live = summary(&revived.host, &session)
        .await
        .expect("the session is listed");
    assert!(live.live, "materialized");
    assert_eq!(live.tag.as_deref(), Some("fix-auth"));
    assert_eq!(
        revived.persistence.read_tag(&session).unwrap().as_deref(),
        Some("fix-auth"),
        "the import carried the label into the database",
    );
    revived.host.shutdown().await;
}

/// A tag is session-scoped, deliberately not branch-scoped, so a head switch
/// cannot move it. A switch rewrites history without changing the row's
/// label or its stored metadata.
#[tokio::test]
async fn a_head_switch_does_not_move_the_tag() {
    let harness = Harness::new(vec![
        finalized_text_message("first"),
        finalized_text_message("second"),
    ]);
    let session = harness.create().await;
    harness.prompt(&session, "one").await;
    harness.prompt(&session, "two").await;
    harness
        .host
        .command(
            &session,
            Command::Tag {
                tag: Some("fix-auth".to_string()),
            },
        )
        .await
        .expect("the tag is accepted");
    assert_eq!(
        tag_of(&harness.host, &session).await.as_deref(),
        Some("fix-auth"),
    );

    // Branch back to an earlier head, which mints a fresh epoch and replaces
    // the session's projection wholesale.
    let head = {
        let handles = harness
            .host
            .local_handles(&session)
            .await
            .expect("live session");
        let log = handles.log.lock().await;
        let head = log.head().cloned().expect("a head");
        let branch = log.all().linearize(&head, AgentId::Main);
        branch
            .entries()
            .iter()
            .rev()
            .nth(2)
            .expect("an earlier entry")
            .id
            .clone()
    };
    harness
        .host
        .command(
            &session,
            Command::Head {
                changes: Default::default(),
                target: HeadTarget::Entry(head),
            },
        )
        .await
        .expect("head switch on an idle session");

    assert_eq!(
        tag_of(&harness.host, &session).await.as_deref(),
        Some("fix-auth"),
        "the label is the session's, not the branch's",
    );
    assert_eq!(
        harness
            .persistence
            .read_tag(&session)
            .expect("read the metadata"),
        Some("fix-auth".to_string()),
        "and the stored metadata the switch could not touch still holds it",
    );
    harness.host.shutdown().await;
}

// ---------------------------------------------------------------------------
// 14c. Archiving
// ---------------------------------------------------------------------------

/// Whether the host's directory reports `session` as archived, `None` when it
/// names no such session.
async fn archived_of(host: &SessionHost, session: &str) -> Option<bool> {
    summary(host, session).await.map(|row| row.archived)
}

/// Archiving puts the bit on the session's row and on the stream, and
/// unarchiving takes it off both. It is display metadata, so the directory is
/// the only place it shows: nothing about the session's state changed, so
/// there is no `state` frame and no entry in the log.
#[tokio::test]
async fn an_archive_reaches_the_row_and_the_directory() {
    let harness = Harness::new(vec![finalized_text_message("stored")]);
    let session = stored_session(&harness).await;
    let mut stream = harness
        .host
        .attach(&[AttachRequest {
            session: session.clone(),
            cursor: None,
        }])
        .await
        .expect("attach");
    frames_until(&mut stream, "caught_up", |frame| {
        matches!(frame, Frame::CaughtUp { .. })
    })
    .await;
    let before = summary(&harness.host, &session).await.expect("listed");
    assert!(!before.archived);
    // Past the debounce of everything above, so a directory frame from here on
    // can only be one the archive earned.
    list_publisher_windows(&mut stream).await;

    harness
        .host
        .command(&session, Command::Archive { archived: true })
        .await
        .expect("the archive is accepted");
    tokio::time::pause();
    let frames = frames_until(&mut stream, "the bit to be published", |frame| {
        matches!(frame, Frame::List { sessions, .. }
        if sessions.iter().any(|entry| entry.id == session && entry.archived))
    })
    .await;
    tokio::time::resume();
    let after = summary(&harness.host, &session).await.expect("listed");
    assert!(
        after.archived,
        "and the row a fresh listing builds carries it too",
    );
    assert_eq!(
        after.last_seq, before.last_seq,
        "the archive appended nothing to the log",
    );
    let published: Vec<&Frame> = frames
        .iter()
        .filter(|frame| !matches!(frame, Frame::List { .. }))
        .collect();
    assert!(
        published.is_empty(),
        "the archive published something besides the directory: {published:?}",
    );
    assert!(
        harness
            .persistence
            .read_archived(&session)
            .expect("the metadata reads"),
        "the bit is in the store, where another host would find it",
    );

    list_publisher_windows(&mut stream).await;
    harness
        .host
        .command(&session, Command::Archive { archived: false })
        .await
        .expect("unarchiving is accepted");
    tokio::time::pause();
    frames_until(&mut stream, "the bit to be dropped", |frame| {
        matches!(frame, Frame::List { sessions, .. }
            if sessions.iter().any(|entry| entry.id == session && !entry.archived))
    })
    .await;
    tokio::time::resume();
    assert_eq!(archived_of(&harness.host, &session).await, Some(false));
    assert!(
        !harness
            .persistence
            .read_archived(&session)
            .expect("the metadata reads"),
        "unarchiving clears the stored bit",
    );

    drop(stream);
    harness.host.shutdown().await;
}

/// Archiving a session that is working is allowed and does nothing to the
/// turn. The bit is display metadata with no lifecycle coupling: refusing here,
/// or cancelling, or releasing, would be exactly the coupling it may not have.
#[tokio::test]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: paced streaming on the successful path"
)]
async fn archiving_a_working_session_leaves_the_turn_alone() {
    let harness = Harness::with_provider(scripted(
        vec![finalized_text_message("a slowly streamed answer")],
        1,
        Duration::from_millis(20),
    ));
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "hi").await;
    // Mid-turn, which is the state this test is about: an archive that landed
    // after the turn had finished would measure nothing.
    let working = bounded("the turn to be in flight", async {
        loop {
            let row = summary(&harness.host, &session).await.expect("listed");
            if row.working {
                return row;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;

    harness
        .host
        .command(&session, Command::Archive { archived: true })
        .await
        .expect("a working session takes the archive");
    let mid_turn = summary(&harness.host, &session).await.expect("listed");
    assert_eq!(
        (mid_turn.live, mid_turn.working, mid_turn.archived),
        (true, true, true),
        "the session is live, still working, and archived",
    );

    // The turn runs to its end and the answer lands, hidden.
    client.pump_until_idle().await;
    let settled = summary(&harness.host, &session).await.expect("listed");
    assert!(
        settled.live && !settled.working,
        "the turn finished on its own terms",
    );
    assert!(
        settled.last_seq.unwrap_or(0) > working.last_seq.unwrap_or(0),
        "and it appended what it was in the middle of: {:?} then {:?}",
        working.last_seq,
        settled.last_seq,
    );
    assert!(settled.archived, "and the session is still archived");

    drop(client);
    harness.host.shutdown().await;
}

/// New work does not un-archive. The bit changes by the archive command and
/// nothing else, so a session someone put away and then prompted stays put
/// away until it is explicitly brought back.
#[tokio::test]
async fn a_prompt_does_not_un_archive_a_session() {
    let harness = Harness::new(vec![finalized_text_message("recorded")]);
    let session = harness.create().await;
    harness
        .host
        .command(&session, Command::Archive { archived: true })
        .await
        .expect("the archive is accepted");

    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "one more thing").await;
    client.pump_until_idle().await;

    let row = summary(&harness.host, &session).await.expect("listed");
    assert!(
        row.last_seq.unwrap_or(0) > 0 && !row.working,
        "the turn ran and settled",
    );
    assert!(row.archived, "and the session is still archived");
    assert!(
        harness
            .persistence
            .read_archived(&session)
            .expect("the metadata reads"),
        "the store says so too: nothing cleared the archived bit",
    );

    drop(client);
    harness.host.shutdown().await;
}

/// A release hands the bit to the row it leaves behind, so a session archived
/// while it was live is archived the instant it goes cold, with no enumeration
/// in between.
///
/// Read off the `list` frames rather than off a fresh listing, because a
/// listing is an enumeration point: it would read stored metadata and
/// repair a handover that never happened, which is exactly the bug this test
/// is for. The stream names no session, so it holds nothing live.
#[tokio::test]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: 200ms idle-retention windows"
)]
async fn a_release_hands_the_archived_bit_to_the_row_it_leaves() {
    let harness = Harness::with_idle_grace(vec![finalized_text_message("recorded")], IDLE_GRACE);
    let session = harness.create().await;
    harness.prompt(&session, "hi").await;
    harness
        .host
        .command(&session, Command::Archive { archived: true })
        .await
        .expect("the archive is accepted");
    // The last enumeration point of this test: from here the directory is
    // served from what the host records about itself.
    let mut stream = harness.host.attach(&[]).await.expect("attach");

    let frames = frames_until(&mut stream, "the session to go cold", |frame| {
        matches!(frame, Frame::List { sessions, .. }
            if sessions.iter().any(|entry| entry.id == session && !entry.live))
    })
    .await;
    let Some(Frame::List { sessions, .. }) = frames.last() else {
        panic!("the frame that ended the wait is the list frame");
    };
    let row = sessions
        .iter()
        .find(|entry| entry.id == session)
        .expect("the released session is in the directory");
    assert!(
        row.archived,
        "the row the release recorded lost the bit its driver held: {row:?}",
    );

    drop(stream);
    harness.host.shutdown().await;
}

/// The bit survives a release and a restart. A host that starts over the store
/// finds it on disk, and materializing the session keeps it.
#[tokio::test]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: 200ms idle-retention windows"
)]
async fn an_archived_bit_survives_a_release_and_a_restart() {
    let harness = Harness::with_idle_grace(vec![finalized_text_message("recorded")], IDLE_GRACE);
    let session = harness.create().await;
    harness.prompt(&session, "hi").await;
    harness
        .host
        .command(&session, Command::Archive { archived: true })
        .await
        .expect("the archive is accepted");
    // Every poll here is an enumeration point, so what this asserts is that a
    // cold row carries the bit at all. The release's own handover is
    // `a_release_hands_the_archived_bit_to_the_row_it_leaves`, which reads the
    // frames instead for exactly that reason.
    let released = until_released(&harness.host, &session).await;
    assert!(released.archived, "the cold row carries the bit");
    harness.host.shutdown().await;

    let revived = harness.revive(Vec::new());
    assert_eq!(
        archived_of(&revived.host, &session).await,
        Some(true),
        "a host that starts over the store finds the bit on disk",
    );

    let row = summary(&revived.host, &session).await;
    assert!(row.is_some_and(|row| !row.live), "cold to begin with");
    revived
        .host
        .local_handles(&session)
        .await
        .expect("materialize the session");
    let live = summary(&revived.host, &session)
        .await
        .expect("the session is listed");
    assert!(live.live, "materialized");
    assert!(
        live.archived,
        "and it did not lose the bit on the way to being live",
    );
    revived.host.shutdown().await;
}

/// A head switch does not move the bit. Archive metadata is session-scoped,
/// so a branch the switch mints cannot carry a different answer.
#[tokio::test]
async fn a_head_switch_does_not_move_the_archived_bit() {
    let harness = Harness::new(vec![
        finalized_text_message("first"),
        finalized_text_message("second"),
    ]);
    let session = harness.create().await;
    harness.prompt(&session, "one").await;
    harness.prompt(&session, "two").await;
    harness
        .host
        .command(&session, Command::Archive { archived: true })
        .await
        .expect("the archive is accepted");

    // Branch back to an earlier head, which mints a fresh epoch and replaces
    // the session's projection wholesale.
    let head = {
        let handles = harness
            .host
            .local_handles(&session)
            .await
            .expect("live session");
        let log = handles.log.lock().await;
        let head = log.head().cloned().expect("a head");
        let branch = log.all().linearize(&head, AgentId::Main);
        branch
            .entries()
            .iter()
            .rev()
            .nth(2)
            .expect("an earlier entry")
            .id
            .clone()
    };
    harness
        .host
        .command(
            &session,
            Command::Head {
                changes: Default::default(),
                target: HeadTarget::Entry(head),
            },
        )
        .await
        .expect("head switch on an idle session");

    assert_eq!(
        archived_of(&harness.host, &session).await,
        Some(true),
        "the bit is the session's, not the branch's",
    );
    assert!(
        harness
            .persistence
            .read_archived(&session)
            .expect("read the metadata"),
        "and the stored metadata the switch could not touch still holds it",
    );
    harness.host.shutdown().await;
}

// ---------------------------------------------------------------------------
// 15. Reads
// ---------------------------------------------------------------------------

/// An attach's `caught_up` answers the task table (with wall-clock
/// timestamps), and the reads answer the branch tree and hello with a
/// `host_id` that survives a restart.
#[tokio::test]
async fn caught_up_answers_tasks_and_the_reads_answer_tree_and_hello() {
    let harness = Harness::with_provider(scripted(
        vec![
            calling(
                "backgrounding it",
                "call-bash",
                "bash",
                serde_json::json!({"command": "sleep 30", "run_in_background": true,
                                   "description": "sleep"}),
            ),
            // Carries usage so the usage read below has something real to
            // report.
            finalized_text_message_with_usage("started it", 1234),
        ],
        0,
        Duration::ZERO,
    ));
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "background something").await;
    client.pump_until_idle().await;

    let before = chrono::Utc::now();
    let mut joiner = harness
        .host
        .attach(&[attach_request(&session)])
        .await
        .expect("attach");
    let block = frames_until(&mut joiner, "caught_up", |frame| {
        matches!(frame, Frame::CaughtUp { .. })
    })
    .await;
    let Some(Frame::CaughtUp { tasks, queues, .. }) = block.last() else {
        panic!("the block ends with caught_up: {block:?}");
    };
    let task = tasks.tasks.first().expect("a task");
    assert_eq!(task.owner, AgentId::Main);
    assert!(!task.call_id.is_empty(), "the launching call is recorded");
    assert!(
        task.started_at <= before,
        "the wall-clock start is in the past: {:?}",
        task.started_at,
    );

    // An idle session has nothing queued, so the queues are asserted where
    // queue state can be built through commands, in
    // `clearing_the_queue_empties_every_agent`.
    assert!(queues.queues.is_empty());

    let tree = harness.host.tree(&session).await.expect("tree read");
    assert!(
        !tree.segments.is_empty(),
        "the session has at least one branch segment",
    );
    assert!(
        tree.segments.iter().any(|segment| segment.on_active_path),
        "the active path is marked",
    );
    // The head travels with the read. It is not derivable from the
    // segments, and a client that renders the tree needs the exact entry.
    let head = tree.head.clone().expect("a session with a turn has a head");
    assert_eq!(
        head,
        harness
            .host
            .local_handles(&session)
            .await
            .expect("live")
            .log
            .lock()
            .await
            .head()
            .cloned()
            .expect("a persisted head"),
    );

    let hello = harness.host.hello();
    assert_eq!(hello.protocol, aj_wire::PROTOCOL_VERSION);
    assert!(!hello.host_id.is_empty());
    assert_eq!(
        hello.working_directory.as_deref(),
        Some(harness._dir.path()),
        "a host serves the directory it was started in",
    );

    harness.host.shutdown().await;
    // A second host over the same store reads back the persisted id.
    let revived = harness.revive(Vec::new());
    assert_eq!(
        revived.host.hello().host_id,
        hello.host_id,
        "the host id is persisted in the session store",
    );
    revived.host.shutdown().await;
}

/// The task-output read answers a session that is not live without
/// materializing it, and the directory carries its row with the stamp its log
/// file bears. The tree read is answered from the store and does not
/// materialize either (`session_host/reads.rs` covers the reads of the store).
#[tokio::test]
async fn reads_do_not_materialize_a_cold_session() {
    let harness = Harness::new(vec![finalized_text_message("on the record")]);
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "hi").await;
    client.pump_until_idle().await;
    drop(client);
    harness.host.shutdown().await;

    let log_modified = harness
        .persistence
        .session_metadata(&session)
        .expect("read persisted metadata")
        .expect("the persisted session")
        .modified_at;

    let revived = harness.revive(Vec::new());
    let is_live = async || {
        revived
            .host
            .sessions()
            .await
            .expect("sessions")
            .sessions
            .into_iter()
            .find(|entry| entry.id == session)
            .expect("the session is listed from disk")
    };
    let cold = is_live().await;
    assert!(!cold.live);
    assert_eq!(
        cold.last_seq, None,
        "a cold row carries no position: producing one would read the log",
    );
    assert_eq!(
        cold.last_activity, log_modified,
        "and its stamp is the persisted session's modification time",
    );

    let err = revived
        .host
        .task_output(&session, 1, 0)
        .await
        .expect_err("a cold session has no tasks");
    assert!(matches!(err, HostError::UnknownTask(1)), "got {err:?}");
    assert!(
        !is_live().await.live,
        "the read did not materialize the session",
    );
    assert!(
        SessionLock::try_acquire(&revived.persistence, &session, "a-rival-writer")
            .expect("try_acquire")
            .is_some(),
        "and did not take its advisory lock",
    );

    // An unknown session is still a 404 rather than a missing task.
    let err = revived
        .host
        .task_output("not-a-session", 1, 0)
        .await
        .expect_err("an unknown session is refused");
    assert!(matches!(err, HostError::UnknownSession(_)), "got {err:?}");

    // The tree read is answered from the store.
    assert!(
        !revived
            .host
            .tree(&session)
            .await
            .expect("tree")
            .segments
            .is_empty(),
    );
    assert!(
        !is_live().await.live,
        "the tree read did not materialize the session",
    );
    revived.host.shutdown().await;
}

/// A live session's mark comes from the host's own bookkeeping, and the cold
/// half of the directory tracks the store rather than a snapshot of it: a log
/// that grows behind the host's back reports its new stamp, a session file
/// that appears is listed, and one that is deleted goes away.
///
/// This is the correctness half of the list-production contract.
/// The caches it exercises are what keep a refresh from re-reading the store,
/// and the unit tests over `ColdSessions` are the oracle for the reads they
/// avoid.
#[tokio::test]
async fn the_directory_follows_the_store_it_caches() {
    let mut harness = Harness::new(vec![finalized_text_message("on the record")]);
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "hi").await;
    client.pump_until_idle().await;
    let logged = {
        let handles = harness
            .host
            .local_handles(&session)
            .await
            .expect("live session");
        handles.log.lock().await.last_seq()
    };
    let live_mark = harness
        .host
        .sessions()
        .await
        .expect("sessions")
        .sessions
        .into_iter()
        .find(|entry| entry.id == session)
        .expect("the live session is listed");
    assert!(live_mark.live && logged > 0);
    assert_eq!(
        live_mark.last_seq,
        Some(logged),
        "a live session's mark is the one the host already holds",
    );
    drop(client);
    harness.host.shutdown().await;

    // The rest is about JSONL sessions that have not been imported, whose
    // rows are read from their files.
    harness.demote_to_jsonl(&session);
    let revived = harness.revive(Vec::new());
    let sessions_dir = revived.persistence.sessions_dir().to_path_buf();
    // The row's activity stamp, or `None` when the directory does not name
    // the session at all.
    let stamp = async |id: &str| {
        revived
            .host
            .sessions()
            .await
            .expect("sessions")
            .sessions
            .into_iter()
            .find(|entry| entry.id == id)
            .map(|entry| entry.last_activity)
    };
    let modified = |id: &str| -> chrono::DateTime<chrono::Utc> {
        std::fs::metadata(sessions_dir.join(format!("{id}.jsonl")))
            .expect("the log")
            .modified()
            .expect("a modification time")
            .into()
    };
    assert_eq!(
        stamp(&session).await,
        Some(modified(&session)),
        "a cold row's stamp is its log file's modification time",
    );

    // A line appended behind this host's back (a sibling process holding the
    // session, say) moves the file's size and modification time, which is what
    // the next enumeration point picks the row up from.
    let appended = serde_json::json!({
        "id": "ffffffff",
        "timestamp": "2024-01-01T00:00:00Z",
        "thread": "meta",
        "type": "system_prompt",
        "text": "appended behind our back",
    });
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(sessions_dir.join(format!("{session}.jsonl")))
        .expect("reopen the log");
    std::io::Write::write_all(&mut file, format!("{appended}\n").as_bytes())
        .expect("append an entry");
    drop(file);
    assert_eq!(
        stamp(&session).await,
        Some(modified(&session)),
        "a log that grew reports the stamp it grew to",
    );

    // A session file that appears is listed, and one that is deleted goes
    // away: the enumeration is what notices either, so no cached verdict can
    // outlive the file it was taken from.
    let appeared = "2000-01-01-00-00-00-000";
    let appeared_path = sessions_dir.join(format!("{appeared}.jsonl"));
    let entry = serde_json::json!({
        "id": "00000000",
        "timestamp": "2024-01-01T00:00:00Z",
        "thread": "meta",
        "type": "system_prompt",
        "text": "a log written behind the host's back",
    });
    std::fs::write(&appeared_path, format!("{entry}\n")).expect("write a session file");
    assert_eq!(
        stamp(appeared).await,
        Some(modified(appeared)),
        "the new file is listed",
    );
    std::fs::remove_file(&appeared_path).expect("delete it again");
    assert_eq!(stamp(appeared).await, None, "and the deleted one is gone");

    let malformed = "1999-01-01-00-00-00-000";
    std::fs::write(
        sessions_dir.join(format!("{malformed}.jsonl")),
        "not json at all\n",
    )
    .expect("write a malformed session file");
    assert_eq!(
        stamp(malformed).await,
        Some(modified(malformed)),
        "session membership does not depend on log contents",
    );
    revived.host.shutdown().await;
}

// ---------------------------------------------------------------------------
// 16. Shutdown
// ---------------------------------------------------------------------------

/// Shutdown stops a running turn where it stands and writes nothing for
/// it: no aborted message, no cancellation notice, no turn end. The
/// transcript ends on the prompt, as after a host that died, the queued
/// follow-up stays stored, and the session lock is released.
#[tokio::test]
async fn shutdown_stops_a_turn_without_writing_its_end() {
    let harness = Harness::with_provider(scripted(
        vec![
            finalized_text_message("an answer streamed slowly enough to be interrupted"),
            finalized_text_message("a queued follow-up shutdown must never start"),
        ],
        1,
        Duration::from_millis(40),
    ));
    let session = harness.create().await;
    let mut stream = harness
        .host
        .attach(&[AttachRequest {
            session: session.clone(),
            cursor: None,
        }])
        .await
        .expect("attach");
    frames_until(&mut stream, "caught_up", |frame| {
        matches!(frame, Frame::CaughtUp { .. })
    })
    .await;
    harness.prompt(&session, "hi").await;
    // Wait until the turn is actually streaming before pulling it down.
    frames_until(&mut stream, "the turn to start streaming", |frame| {
        matches!(
            frame,
            Frame::Event { event, .. }
                if matches!(event.known(), Some(AgentEvent::MessageUpdate { .. }))
        )
    })
    .await;
    harness
        .prompt(&session, "do this after the current turn")
        .await;
    let handles = harness.host.local_handles(&session).await;
    let handles = handles.expect("live session");
    let (_, follow_up) = queued_messages(&handles.journal, AgentId::Main);
    drop(handles);
    assert_eq!(
        follow_up.len(),
        1,
        "the queued follow-up must be present or the draining-wake assertion measures nothing",
    );

    harness.host.shutdown().await;

    let mut teardown_frames = Vec::new();
    while let Some(frame) = bounded("the shutdown stream to close", stream.recv()).await {
        teardown_frames.push(frame);
    }
    assert!(
        stored_messages(&teardown_frames).is_empty(),
        "the stopped turn published no terminal message: {teardown_frames:?}"
    );
    assert!(
        !notice(&teardown_frames, CANCELLED),
        "a shutdown is not a cancel: {:?}",
        events(&teardown_frames)
            .iter()
            .map(event_kind)
            .collect::<Vec<_>>()
    );
    assert!(
        teardown_frames.iter().all(|frame| !matches!(
            frame,
            Frame::Event { event, .. }
                if matches!(event.known(), Some(AgentEvent::AgentStart { .. }))
        )),
        "stopping the turn did not wake its queued follow-up"
    );

    // Read the log back the way a resume would, so the assertions are
    // about entries rather than about substrings of a file.
    let reopened = aj_session::SessionLog::resume(&harness.persistence, &session).expect("resume");
    let all = reopened.all();
    let kinds: Vec<&aj_session::LogEntryKind> = all
        .entries_in_order()
        .into_iter()
        .map(|entry| &entry.entry)
        .collect();
    assert!(
        kinds
            .iter()
            .any(|kind| matches!(kind, aj_session::LogEntryKind::SystemPrompt { .. })),
        "the buffered system-prompt root reached disk: {kinds:?}",
    );
    assert!(
        kinds
            .iter()
            .any(|kind| matches!(kind, aj_session::LogEntryKind::ThinkingChange { .. })),
        "and so did the buffered seed settings entries: {kinds:?}",
    );
    // The turn wrote its user message and nothing after it.
    let roles: Vec<&str> = reopened
        .all()
        .entries_in_order()
        .into_iter()
        .filter_map(|entry| match &entry.entry {
            aj_session::LogEntryKind::Message { message } => match message.as_stored_wire()? {
                aj_models::types::Message::User(_) => Some("user"),
                aj_models::types::Message::Assistant(_) => Some("assistant"),
                aj_models::types::Message::ToolResult(_) => Some("tool_result"),
            },
            _ => None,
        })
        .collect();
    assert_eq!(roles, vec!["user"], "the stopped turn left no message");
    assert_eq!(
        reopened.turn(AgentId::Main),
        aj_session::TurnState::Interrupted,
        "the turn reads as one its host abandoned"
    );
    let rows = harness.persistence.stored_rows(&session);
    assert!(
        rows.iter()
            .any(|row| row.starts_with("pending") && row.contains("do this after")),
        "the follow-up is still stored: {rows:?}"
    );
    drop(reopened);

    let reacquired = SessionLock::try_acquire(&harness.persistence, &session, "a-rival-writer")
        .expect("try_acquire")
        .expect("shutdown released the session lock");
    drop(reacquired);
}

/// A settings change on a stored session is committed when its command
/// answers, with no message behind it and no shutdown to force it out.
#[tokio::test]
async fn a_settings_change_is_stored_when_its_command_answers() {
    let harness = Harness::new(vec![finalized_text_message("on the record")]);
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "hi").await;
    client.pump_until_idle().await;

    harness
        .host
        .command(
            &session,
            Command::Settings(SettingsChange {
                agent: AgentId::Main,
                persist: PersistAction::None,
                axis: SettingsAxis::Thinking(Some(aj_models::ThinkingConfig::High)),
            }),
        )
        .await
        .expect("thinking change");

    // Read while the host is still live, as a crash would leave the store.
    let levels = thinking_levels_on_disk(&harness, &session);
    assert_eq!(
        levels.last().map(String::as_str),
        Some("high"),
        "{levels:?}"
    );
    drop(client);
    harness.host.shutdown().await;
}

/// Every thinking level the store holds, in append order.
fn thinking_levels_on_disk(harness: &Harness, session: &str) -> Vec<String> {
    let log = SessionLog::resume(&harness.persistence, session).expect("read persisted log");
    log.all()
        .entries_in_order()
        .into_iter()
        .filter_map(|entry| match &entry.entry {
            aj_session::LogEntryKind::ThinkingChange { level } => Some(level.clone()),
            _ => None,
        })
        .collect()
}

/// The frames a cancelled turn publishes still bracket the transcript: the
/// aborted turn's terminal `MessageEnd` reaches attached clients before the
/// stream closes.
#[tokio::test]
async fn a_cancelled_turn_publishes_its_terminal_message() {
    let harness = Harness::with_provider(scripted(
        vec![finalized_text_message(
            "an answer streamed slowly enough to be interrupted",
        )],
        1,
        Duration::from_millis(40),
    ));
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "hi").await;
    frames_until(&mut client.stream, "the turn to start streaming", |frame| {
        matches!(
            frame,
            Frame::Event { event, .. }
                if matches!(event.known(), Some(AgentEvent::MessageUpdate { .. }))
        )
    })
    .await;

    harness
        .host
        .command(
            &session,
            Command::Cancel {
                agent: AgentId::Main,
            },
        )
        .await
        .expect("cancel");
    let frames = client.pump_until_idle().await;

    assert!(!client.client.working(), "the session is idle again");
    assert!(
        notice(&frames, CANCELLED),
        "the turn ended as a cancellation rather than on its own: {:?}",
        events(&frames).iter().map(event_kind).collect::<Vec<_>>(),
    );
    assert_no_dangling(&client.chat);
    let state = format!("{:?}", client.canonical());
    assert!(
        state.contains("finalized: true"),
        "the aborted turn's message was finalized: {state}",
    );
    harness.host.shutdown().await;
}

/// Every session the host holds is torn down, not just the first.
#[tokio::test]
async fn shutdown_releases_every_session() {
    let harness = Harness::new(Vec::new());
    let first = harness.create().await;
    let second = harness.create().await;
    let subscriber = harness
        .host
        .attach(&[AttachRequest {
            session: first.clone(),
            cursor: None,
        }])
        .await
        .expect("attach");

    harness.host.shutdown().await;

    for session in [&first, &second] {
        let lock = SessionLock::try_acquire(&harness.persistence, session, "a-rival-writer")
            .expect("try_acquire")
            .expect("every session's lock is released");
        drop(lock);
    }
    // The stream ends rather than stalling: `recv` yields whatever was
    // queued and then `None`.
    let mut subscriber = subscriber;
    while bounded("the subscriber stream to close", subscriber.recv())
        .await
        .is_some()
    {}
}

/// A detached sub-agent is a real background task, not part of the parent
/// turn. Shutdown stops its run where it stands, as a host that died does:
/// no `TaskEnd`, no `SubAgentEnd` and no terminal message of its turn is
/// published or stored.
#[tokio::test]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: paced streaming on the successful path"
)]
async fn shutdown_stops_a_detached_sub_agents_run_without_ending_it() {
    let harness = detached_sub_harness();
    let session = harness.create().await;
    let mut stream = harness
        .host
        .attach(&[attach_request(&session)])
        .await
        .expect("attach");
    frames_until(&mut stream, "caught_up", |frame| {
        matches!(frame, Frame::CaughtUp { .. })
    })
    .await;
    harness
        .prompt(&session, "look into it in the background")
        .await;
    let started = frames_until(&mut stream, "the detached task to start", |frame| {
        matches!(
            frame,
            Frame::Event { event, .. }
                if matches!(
                    event.known(),
                    Some(AgentEvent::TaskStart {
                        kind: TaskKind::Agent { agent_id: 1, .. },
                        ..
                    })
                )
        )
    })
    .await;
    let task = started
        .iter()
        .find_map(|frame| match frame {
            Frame::Event { event, .. } => match event.known() {
                Some(AgentEvent::TaskStart { task_id, .. }) => Some(*task_id),
                _ => None,
            },
            _ => None,
        })
        .expect("the running detached task has an id");
    assert_eq!(
        running_agent_task(&harness, &session).await,
        Some(task),
        "the fixture reached a live detached driver before shutdown"
    );

    harness.host.shutdown().await;

    let mut teardown = Vec::new();
    while let Some(frame) = bounded("the shutdown stream to close", stream.recv()).await {
        teardown.push(frame);
    }
    // The run's end would be an entry, its task's an event.
    let ended = placed(&teardown).iter().any(|placed| {
        matches!(
            placed.entry.entry,
            aj_session::LogEntryKind::SubAgentEnd { .. }
        )
    }) || teardown.iter().any(|frame| {
        matches!(frame, Frame::Event { event, .. }
            if matches!(event.known(),
                Some(AgentEvent::TaskEnd { task_id, .. }) if *task_id == task))
    });
    assert!(
        !ended,
        "the shutdown ended the run: {:?}",
        events(&teardown).iter().map(event_kind).collect::<Vec<_>>()
    );
    let stored = harness.stored(&session).to_string();
    assert!(!stored.contains("sub_agent_end"), "{stored}");
    assert!(
        !stored.contains("\"stop_reason\":\"Aborted\""),
        "the stopped run stored no aborted message: {stored}"
    );
    // Nothing is saved for the run at shutdown. Its spawn record and its
    // working turn are what the next open closes it by.
    let rows = harness.persistence.stored_rows(&session);
    let pending = |row: &&String| row.starts_with("pending");
    assert_eq!(rows.iter().filter(pending).count(), 0, "{rows:?}");
}

/// A producer can finish the attach block before the client performs the extra
/// receive that observes its channel disconnect. Final fanout close still
/// drains live terminal frames in that state instead of mistaking the block for
/// an aborted partial one.
#[tokio::test]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: paced streaming on the successful path"
)]
async fn shutdown_preserves_terminal_frames_when_block_completion_is_not_yet_observed() {
    let harness = Harness::with_provider(scripted(
        vec![finalized_text_message(
            "an answer long enough to keep the turn visibly running",
        )],
        1,
        Duration::from_millis(10),
    ));
    let session = harness.create().await;
    let mut stream = harness
        .host
        .attach(&[attach_request(&session)])
        .await
        .expect("attach");
    frames_until(&mut stream, "caught_up", |frame| {
        matches!(frame, Frame::CaughtUp { .. })
    })
    .await;
    // Do not receive again. The producer closes the block channel after this
    // task consumed CaughtUp, but Attachment has not observed that close.
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }

    harness.prompt(&session, "answer this").await;
    let running = harness.host.sessions().await.expect("session directory");
    assert!(
        running
            .sessions
            .iter()
            .any(|row| row.id == session && row.working),
        "the fixture reached a live turn after block production completed: {running:?}"
    );
    bounded("the turn to finish without draining its stream", async {
        loop {
            let directory = harness.host.sessions().await.expect("session directory");
            if directory
                .sessions
                .iter()
                .any(|row| row.id == session && !row.working)
            {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;

    harness.host.shutdown().await;

    let mut queued = Vec::new();
    while let Some(frame) = bounded("the completed attachment to reach EOF", stream.recv()).await {
        queued.push(frame);
    }
    assert!(
        stored_messages(&queued)
            .iter()
            .any(|(agent, _)| *agent == AgentId::Main),
        "the completed block continues into its queued terminal frames: {queued:?}"
    );
}

/// Drain mode begins when shutdown is queued, not only when the driver reaches
/// that request. A task ending behind an in-flight command must not start a
/// wake that consumes its notice before teardown.
#[tokio::test]
async fn shutdown_suppresses_a_task_wake_queued_behind_an_in_flight_command() {
    let harness = Harness::with_provider(scripted(
        vec![
            calling(
                "starting it",
                "call-bash",
                "bash",
                serde_json::json!({
                    "command": "echo started; sleep 30",
                    "run_in_background": true,
                    "description": "sleep"
                }),
            ),
            finalized_text_message("the task is running"),
            finalized_text_message("shutdown must not start this wake"),
        ],
        0,
        Duration::ZERO,
    ));
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "start background work").await;
    client.pump_until_idle().await;
    let handles = harness
        .host
        .local_handles(&session)
        .await
        .expect("live session");
    let task = handles
        .task_registry
        .snapshot()
        .into_iter()
        .find(|task| {
            matches!(task.kind, TaskKind::Bash { .. }) && task.status == TaskStatus::Running
        })
        .expect("the fixture has a live detached bash task")
        .id;
    // The kill below is for a command that runs. One that lands before
    // the command has started is another case: the stop then takes as long
    // as the grace before `SIGKILL`. So the command's first output is seen
    // before it is killed.
    let (_, output) = handles.task_registry.read(task).expect("the task's output");
    let output = output.spill_path.expect("a bash task writes to a file");
    bounded("the command to start", async {
        while std::fs::metadata(&output).map_or(0, |file| file.len()) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await;
    let held = handles.log.lock().await;
    assert!(
        handles.log.try_lock().is_err(),
        "the fixture holds the settings command behind the log lock"
    );
    let command_host = harness.host.clone();
    let command_session = session.clone();
    let command = tokio::spawn(async move {
        command_host
            .command(
                &command_session,
                Command::Settings(SettingsChange {
                    agent: AgentId::Main,
                    persist: PersistAction::None,
                    axis: SettingsAxis::Thinking(Some(aj_models::ThinkingConfig::High)),
                }),
            )
            .await
    });
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert!(
        !command.is_finished(),
        "the command must be in flight or the task end cannot queue behind it"
    );

    assert!(handles.task_registry.kill(task), "kill the live task");
    assert!(
        handles.task_registry.quiesce(Duration::from_secs(2)).await,
        "the killed task driver emitted its TaskEnd before shutdown"
    );
    assert!(
        waiting_notices(&handles.journal, AgentId::Main) > 0,
        "the task notification is ready for the wake this test must suppress"
    );
    let shutdown_host = harness.host.clone();
    let shutdown = tokio::spawn(async move { shutdown_host.shutdown().await });
    bounded("shutdown to own the session", async {
        loop {
            if harness
                .host
                .published_directory()
                .await
                .sessions
                .iter()
                .all(|row| !row.live)
            {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert!(
        !command.is_finished() && !shutdown.is_finished(),
        "the command still stands ahead of the queued shutdown request"
    );

    drop(held);
    bounded("the in-flight command to finish", command)
        .await
        .expect("command task")
        .expect("command completed before shutdown");
    bounded("host shutdown", shutdown)
        .await
        .expect("shutdown task");
    let mut teardown = Vec::new();
    while let Some(frame) = bounded("the shutdown stream to close", client.stream.recv()).await {
        teardown.push(frame);
    }
    let task_end = teardown
        .iter()
        .position(|frame| matches!(frame, Frame::Event { event, .. }
            if matches!(event.known(), Some(AgentEvent::TaskEnd { task_id, .. }) if *task_id == task)))
        .unwrap_or_else(|| panic!("the staged TaskEnd reached the client: {teardown:?}"));
    assert!(
        teardown[task_end + 1..].iter().all(|frame| !matches!(
            frame,
            Frame::Event { event, .. }
                if matches!(event.known(), Some(AgentEvent::AgentStart { agent_id: AgentId::Main, .. }))
        )),
        "shutdown did not start a wake from the queued TaskEnd: {:?}",
        &teardown[task_end..]
    );
    assert!(
        waiting_notices(&handles.journal, AgentId::Main) > 0,
        "no shutdown wake consumed the task notification"
    );
}

/// A live detached driver keeps shutdown pending and the advisory lock held
/// until the registry can publish terminal state, however long cleanup takes.
#[tokio::test(start_paused = true)]
async fn shutdown_waits_for_detached_driver_ownership_before_lock_release() {
    let harness = Harness::new(Vec::new());
    let session = harness.create().await;
    let handles = harness
        .host
        .local_handles(&session)
        .await
        .expect("live session");
    let registry = handles.task_registry.clone();
    let (task, _cancel, driver) = registry.register_driver(
        AgentId::Main,
        "staged-call".to_string(),
        TaskKind::Bash {
            command: "staged detached process".to_string(),
        },
        "staged detached process".to_string(),
        Arc::new(FixedTaskOutput),
    );
    let (release, held) = tokio::sync::oneshot::channel();
    driver.spawn(async move {
        let _ = held.await;
    });

    let shutdown_host = harness.host.clone();
    let shutdown = tokio::spawn(async move { shutdown_host.shutdown().await });
    for _ in 0..31 {
        tokio::time::advance(Duration::from_secs(1)).await;
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
    }

    assert!(
        !shutdown.is_finished(),
        "the host reported shutdown while its detached driver remained live"
    );
    assert_eq!(registry.status(task), Some(TaskStatus::Running));
    assert!(
        SessionLock::try_acquire(&harness.persistence, &session, "a-rival-writer")
            .expect("try_acquire")
            .is_none(),
        "shutdown released the advisory lock ahead of detached-driver completion"
    );

    release.send(()).expect("release staged detached driver");
    bounded("shutdown to observe detached-driver completion", shutdown)
        .await
        .expect("shutdown task");
    assert_eq!(registry.status(task), Some(TaskStatus::Killed));
    assert!(registry.quiesce(Duration::ZERO).await);
    let rival = SessionLock::try_acquire(&harness.persistence, &session, "a-rival-writer")
        .expect("try_acquire")
        .expect("the rival lock follows detached-driver completion");
    drop(rival);
}

/// Dropping the final host aborts the session driver before `wind_down`.
/// The session owner still ends the driver of a recorded background command
/// before its advisory lock becomes available to a rival writer. The command
/// itself belongs to its record and keeps running.
#[tokio::test]
async fn host_drop_lets_go_of_recorded_bash_before_releasing_the_session_lock() {
    let harness = Harness::with_provider(scripted(
        vec![
            calling(
                "starting it",
                "call-bash",
                "bash",
                serde_json::json!({
                    "command": "sleep 30",
                    "run_in_background": true,
                    "description": "sleep"
                }),
            ),
            finalized_text_message("the task is running"),
        ],
        0,
        Duration::ZERO,
    ));
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "start background work").await;
    client.pump_until_idle().await;
    let handles = harness
        .host
        .local_handles(&session)
        .await
        .expect("live session");
    let task = handles
        .task_registry
        .snapshot()
        .into_iter()
        .find(|task| {
            matches!(task.kind, TaskKind::Bash { .. }) && task.status == TaskStatus::Running
        })
        .expect("the fixture has a live detached bash driver")
        .id;
    let recorded = harness.persistence.recorded_tasks(&session);
    let [(_, pid)] = recorded[..] else {
        panic!("the fixture records its one task: {recorded:?}");
    };
    assert!(process_running(pid));
    let held = handles.log.lock().await;
    drop(harness.host);
    assert!(
        SessionLock::try_acquire(&harness.persistence, &session, "a-rival-writer")
            .expect("try_acquire")
            .is_none(),
        "dropping the host does not synchronously release detached-process ownership"
    );

    let rival = bounded("host drop to release detached-process ownership", async {
        loop {
            if let Some(lock) =
                SessionLock::try_acquire(&harness.persistence, &session, "a-rival-writer")
                    .expect("try_acquire")
            {
                return lock;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert_eq!(
        handles.task_registry.status(task),
        None,
        "the registry let go of the task before lock release"
    );
    assert!(process_running(pid), "the command outlives its host");
    assert_eq!(
        harness.persistence.recorded_tasks(&session),
        vec![(task, pid)],
        "the record is what a later host finds the command by"
    );
    assert!(
        handles.task_registry.quiesce(Duration::ZERO).await,
        "lock release includes real detached-driver completion"
    );
    assert!(handles.journal.is_closed());
    drop(rival);
    drop(held);
}

/// Shutdown stops detached work only once the session is closed for
/// writing. A command the driver is in the middle of ends first, as it
/// would have, and until then no task is cancelled: one cancelled while
/// the session can still be written would record its own end. The session
/// owner keeps the advisory lock throughout.
#[tokio::test]
async fn shutdown_stops_detached_tasks_only_once_the_session_is_closed() {
    let harness = Harness::new(Vec::new());
    let session = harness.create().await;
    let handles = harness
        .host
        .local_handles(&session)
        .await
        .expect("live session");
    let registry = handles.task_registry.clone();
    let (task, cancel, driver) = registry.register_driver(
        AgentId::Main,
        "test-call".to_string(),
        TaskKind::Agent {
            agent_id: 1,
            task: "wait for session stop".to_string(),
        },
        "agent 1".to_string(),
        Arc::new(FixedTaskOutput),
    );
    let (cancelled_tx, cancelled_rx) = tokio::sync::oneshot::channel();
    let journal = handles.journal.clone();
    driver.spawn(async move {
        cancel.cancelled().await;
        let _ = cancelled_tx.send(journal.is_closed());
    });
    let held = handles.log.lock().await;
    let command_host = harness.host.clone();
    let command_session = session.clone();
    let command = tokio::spawn(async move {
        command_host
            .command(
                &command_session,
                Command::Settings(SettingsChange {
                    agent: AgentId::Main,
                    persist: PersistAction::None,
                    axis: SettingsAxis::Thinking(Some(aj_models::ThinkingConfig::High)),
                }),
            )
            .await
    });
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert!(
        !command.is_finished(),
        "the command is blocked on the held log"
    );

    let shutdown_host = harness.host.clone();
    let shutdown = tokio::spawn(async move { shutdown_host.shutdown().await });
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert!(
        !shutdown.is_finished() && !command.is_finished(),
        "the shutdown waits behind the command"
    );
    assert_eq!(
        registry.status(task),
        Some(TaskStatus::Running),
        "nothing is cancelled while the session can still be written"
    );
    assert!(!handles.journal.is_closed());
    assert!(
        SessionLock::try_acquire(&harness.persistence, &session, "a-rival-writer")
            .expect("try_acquire")
            .is_none(),
        "the session owner holds the lock"
    );

    drop(held);
    command
        .await
        .expect("command task")
        .expect("in-flight command completes");
    let closed_first = bounded("the detached task to observe host shutdown", cancelled_rx)
        .await
        .expect("cancellation observation");
    assert!(
        closed_first,
        "the session was closed before the task was stopped"
    );
    shutdown.await.expect("shutdown task");
}

/// Foreground turns are not displayed background-task entries, but they can
/// write the log and own tool cleanup. The session completion barrier includes
/// them for the whole spawned future lifetime.
#[tokio::test]
async fn a_driven_foreground_turn_is_part_of_session_cleanup_ownership() {
    let harness = Harness::with_provider(scripted(
        vec![finalized_text_message(
            "an answer long enough to remain in flight while ownership is inspected",
        )],
        1,
        Duration::from_millis(20),
    ));
    let session = harness.create().await;
    let mut stream = harness
        .host
        .attach(&[attach_request(&session)])
        .await
        .expect("attach");
    frames_until(&mut stream, "caught_up", |frame| {
        matches!(frame, Frame::CaughtUp { .. })
    })
    .await;
    harness.prompt(&session, "answer this").await;
    frames_until(&mut stream, "the foreground provider to stream", |frame| {
        matches!(
            frame,
            Frame::Event { event, .. }
                if matches!(
                    event.known(),
                    Some(AgentEvent::MessageUpdate { agent_id: AgentId::Main, .. })
                )
        )
    })
    .await;
    let handles = harness
        .host
        .local_handles(&session)
        .await
        .expect("live session");
    assert!(
        !handles.task_registry.quiesce(Duration::ZERO).await,
        "a foreground turn retains the session completion barrier"
    );

    harness.host.shutdown().await;
    assert!(
        handles.task_registry.quiesce(Duration::ZERO).await,
        "turn cancellation completion releases the session barrier"
    );
}

/// Dropping the final host aborts the inner driver and its foreground turn set.
/// The turn and a foreground Bash process's asynchronous drop cleanup remain
/// part of the session owner, so neither can outlive the advisory lock.
#[cfg(target_os = "linux")]
#[tokio::test]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: 2s TERM grace before forced process reaping"
)]
async fn host_drop_reaps_foreground_bash_before_releasing_the_lock() {
    let process_dir = TempDir::new().expect("process tempdir");
    let pid_path = process_dir.path().join("foreground-bash.pid");
    let command = format!(
        "trap '' TERM; printf '%s' $$ > '{}'; while :; do sleep 1; done",
        pid_path.display()
    );
    let harness = Harness::with_provider(scripted(
        vec![calling(
            "running until host drop",
            "call-bash",
            "bash",
            serde_json::json!({
                "command": command,
                "description": "ignore TERM until forced cleanup"
            }),
        )],
        0,
        Duration::ZERO,
    ));
    let session = harness.create().await;
    let mut stream = harness
        .host
        .attach(&[attach_request(&session)])
        .await
        .expect("attach");
    frames_until(&mut stream, "caught_up", |frame| {
        matches!(frame, Frame::CaughtUp { .. })
    })
    .await;
    harness.prompt(&session, "run the command").await;
    frames_until(
        &mut stream,
        "foreground Bash to report output state",
        |frame| {
            matches!(
                frame,
                Frame::Event { event, .. }
                    if matches!(
                        event.known(),
                        Some(AgentEvent::ToolExecutionUpdate {
                            agent_id: AgentId::Main,
                            tool,
                            ..
                        }) if tool == "bash"
                    )
            )
        },
    )
    .await;
    bounded("foreground Bash to publish its pid", async {
        while !std::fs::metadata(&pid_path).is_ok_and(|metadata| metadata.len() > 0) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    let pid: u32 = std::fs::read_to_string(&pid_path)
        .unwrap_or_default()
        .trim()
        .parse()
        .unwrap_or_else(|_| panic!("foreground Bash did not publish its pid at {pid_path:?}"));
    assert!(
        PathBuf::from(format!("/proc/{pid}")).exists(),
        "the process must be live before host drop or the reap assertion measures nothing"
    );
    let handles = harness
        .host
        .local_handles(&session)
        .await
        .expect("live session");
    let held = handles.log.lock().await;
    assert!(
        !handles.task_registry.quiesce(Duration::ZERO).await,
        "the foreground turn is owned before host drop"
    );
    drop(harness.host);
    assert!(
        SessionLock::try_acquire(&harness.persistence, &session, "a-rival-writer")
            .expect("try_acquire")
            .is_none(),
        "dropping the host does not synchronously release process ownership"
    );

    let rival = bounded("host drop to release foreground-process ownership", async {
        loop {
            if let Some(lock) =
                SessionLock::try_acquire(&harness.persistence, &session, "a-rival-writer")
                    .expect("try_acquire")
            {
                return lock;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(handles.task_registry.quiesce(Duration::ZERO).await);
    assert!(handles.journal.is_closed());
    assert!(
        !process_running(pid),
        "lock release preceded the foreground command's reaped terminal state"
    );
    drop(rival);
    drop(held);
}

/// The outer session owner, not the inner driver, owns the advisory lock. A
/// process-kind task that has passed the driver's bounded grace but is still
/// reaping keeps that lock until its tracked future actually returns.
#[tokio::test(start_paused = true)]
async fn session_owner_retains_the_lock_while_a_non_abortable_task_reaps() {
    let harness = Harness::new(Vec::new());
    let session = harness.create().await;
    let handles = harness
        .host
        .local_handles(&session)
        .await
        .expect("live session");
    let registry = handles.task_registry.clone();
    let (task, cancel, driver) = registry.register_driver(
        AgentId::Main,
        "test-call".to_string(),
        TaskKind::Bash {
            command: "a deliberately slow reap".to_string(),
        },
        "slow reap".to_string(),
        Arc::new(FixedTaskOutput),
    );
    let driver_registry = registry.clone();
    driver.spawn(async move {
        cancel.cancelled().await;
        // Longer than the driver's five-second background-task grace. Bash
        // drivers are not force-aborted because dropping one would detach its
        // process reap, so the outer owner must retain the session instead.
        tokio::time::sleep(Duration::from_secs(10)).await;
        driver_registry.set_status(task, TaskStatus::Killed);
    });

    let shutdown_host = harness.host.clone();
    let shutdown = tokio::spawn(async move { shutdown_host.shutdown().await });
    bounded("shutdown to claim the host", async {
        loop {
            if harness.host.sessions().await.is_err() {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    tokio::time::advance(Duration::from_secs(6)).await;
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert!(
        !shutdown.is_finished() && registry.status(task) == Some(TaskStatus::Running),
        "the fixture reached owner-level reap after the inner driver's grace"
    );
    assert!(
        SessionLock::try_acquire(&harness.persistence, &session, "a-rival-writer")
            .expect("try_acquire")
            .is_none(),
        "the advisory lock cannot precede tracked task-driver completion"
    );

    tokio::time::advance(Duration::from_secs(5)).await;
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    shutdown.await.expect("shutdown task");
    assert_eq!(registry.status(task), Some(TaskStatus::Killed));
    assert!(registry.quiesce(Duration::ZERO).await);
    let rival = SessionLock::try_acquire(&harness.persistence, &session, "a-rival-writer")
        .expect("try_acquire")
        .expect("tracked task completion releases the session owner");
    drop(rival);
}

/// A detached agent can already be inside the journal
/// when graceful task quiescence expires. Forced task teardown drains that
/// invocation before the old session lock is released.
#[tokio::test(start_paused = true)]
async fn timed_out_background_agent_cannot_append_after_a_rival_takes_the_lock() {
    let (capture, start) = trace_capture();
    let harness = detached_sub_harness();
    let session = harness.create().await;
    let mut stream = harness
        .host
        .attach(&[attach_request(&session)])
        .await
        .expect("attach");
    frames_until(&mut stream, "caught_up", |frame| {
        matches!(frame, Frame::CaughtUp { .. })
    })
    .await;
    harness
        .prompt(&session, "look into it in the background")
        .await;
    frames_until(&mut stream, "the detached provider to stream", |frame| {
        matches!(
            frame,
            Frame::Event { event, .. }
                if matches!(
                    event.known(),
                    Some(AgentEvent::MessageUpdate { agent_id: AgentId::Sub(1), .. })
                )
        )
    })
    .await;
    let task = running_agent_task(&harness, &session)
        .await
        .expect("the streaming detached agent has a running task entry");
    let handles = harness
        .host
        .local_handles(&session)
        .await
        .expect("live session");
    let held = handles.log.lock().await;
    let old_len = held.len();
    // The entire scripted response costs less than this. Remaining Running
    // afterward means its terminal durable event reached the listener and is
    // parked on the held log rather than still streaming from the provider.
    tokio::time::advance(Duration::from_secs(10)).await;
    for _ in 0..40 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        handles.task_registry.status(task),
        Some(TaskStatus::Running),
        "the old detached writer is admitted and blocked on persistence"
    );

    harness.host.shutdown().await;

    assert_eq!(
        handles.task_registry.status(task),
        Some(TaskStatus::Killed),
        "the timed-out detached writer was forced down"
    );
    assert!(
        handles.task_registry.quiesce(Duration::ZERO).await,
        "shutdown awaited the detached driver, not only its display status"
    );
    assert!(
        handles.journal.is_closed(),
        "the session owner fenced every snapshotted persistence invocation before releasing its lock"
    );
    let traces = traces_since(&capture, start);
    assert!(
        traces.lines().any(|line| line.contains(&session)
            && line.contains("background task quiesce")
            && line.contains("session owner retains reap responsibility")),
        "the fixture exercised the timed-out task path: {traces}"
    );
    let rival = SessionLock::try_acquire(&harness.persistence, &session, "a-rival-writer")
        .expect("try_acquire")
        .expect("the rival lock follows the old writer fence");
    drop(rival);
    drop(held);
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    let resumed = SessionLog::resume(&harness.persistence, &session).expect("resume log");
    assert_eq!(
        resumed.len(),
        old_len,
        "no snapshotted old listener appended after the rival acquired the lock"
    );
}

/// Park a settings command on a log the caller holds. The driver runs
/// commands in turn, so a shutdown queued behind it waits for the log too.
async fn park_a_command_on_the_log(
    harness: &Harness,
    session: &str,
) -> tokio::task::JoinHandle<Result<CommandOutcome, HostError>> {
    let (host, session) = (harness.host.clone(), session.to_string());
    let command = tokio::spawn(async move {
        let change = Command::Settings(SettingsChange {
            agent: AgentId::Main,
            persist: PersistAction::None,
            axis: SettingsAxis::Thinking(Some(aj_models::ThinkingConfig::High)),
        });
        host.command(&session, change).await
    });
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert!(!command.is_finished(), "the command is parked on the log");
    command
}

/// A later shutdown caller cannot interfere with the owner already winding
/// drivers down or close attachment streams before that work completes.
#[tokio::test]
async fn concurrent_shutdown_does_not_close_the_owners_fanout_early() {
    let harness = Harness::new(Vec::new());
    let session = harness.create().await;
    let mut stream = harness
        .host
        .attach(&[attach_request(&session)])
        .await
        .expect("attach");
    frames_until(&mut stream, "caught_up", |frame| {
        matches!(frame, Frame::CaughtUp { .. })
    })
    .await;
    let log = harness
        .host
        .local_handles(&session)
        .await
        .expect("live session")
        .log;
    let held = log.lock().await;
    let parked = park_a_command_on_the_log(&harness, &session).await;

    let first_host = harness.host.clone();
    let first = tokio::spawn(async move { first_host.shutdown().await });
    bounded("the first caller to claim shutdown", async {
        loop {
            if harness.host.sessions().await.is_err() {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    let second_host = harness.host.clone();
    let second = tokio::spawn(async move { second_host.shutdown().await });
    tokio::task::yield_now().await;
    assert!(
        !second.is_finished(),
        "the later caller waits for the first teardown to complete"
    );
    while stream.try_recv().is_some() {}
    assert!(
        tokio::time::timeout(Duration::from_millis(20), stream.recv())
            .await
            .is_err(),
        "the later caller closed fanout while the owner was still winding down"
    );

    drop(held);
    bounded("the parked command", parked)
        .await
        .expect("command task")
        .expect("the command finished before teardown");
    bounded("the teardown owner to finish", first)
        .await
        .expect("first shutdown task");
    bounded("the waiting shutdown caller to finish", second)
        .await
        .expect("second shutdown task");
    while bounded("fanout to close after teardown", stream.recv())
        .await
        .is_some()
    {}
}

/// Cancelling a shutdown caller cannot cancel the host-owned teardown task.
/// A later caller waits for that same task rather than reporting completion
/// while its drivers and advisory locks are still live.
#[tokio::test]
async fn cancelling_a_shutdown_caller_leaves_the_owned_reaper_and_waiters_intact() {
    let harness = Harness::new(Vec::new());
    let session = harness.create().await;
    let mut stream = harness
        .host
        .attach(&[attach_request(&session)])
        .await
        .expect("attach");
    frames_until(&mut stream, "caught_up", |frame| {
        matches!(frame, Frame::CaughtUp { .. })
    })
    .await;
    let log = harness
        .host
        .local_handles(&session)
        .await
        .expect("live session")
        .log;
    let held = log.lock().await;
    let command_host = harness.host.clone();
    let command_session = session.clone();
    let command = tokio::spawn(async move {
        command_host
            .command(
                &command_session,
                Command::Settings(SettingsChange {
                    agent: AgentId::Main,
                    persist: PersistAction::None,
                    axis: SettingsAxis::Thinking(Some(aj_models::ThinkingConfig::High)),
                }),
            )
            .await
    });
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert!(
        !command.is_finished(),
        "the command must be stuck ahead of Shutdown or owner cancellation measures nothing"
    );
    let owner_host = harness.host.clone();
    let owner = tokio::spawn(async move { owner_host.shutdown().await });
    bounded("the owner to drain the session map", async {
        loop {
            let directory = harness.host.published_directory().await;
            if directory.sessions.iter().all(|row| !row.live) {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;

    owner.abort();
    assert!(
        owner
            .await
            .expect_err("the owner task was cancelled")
            .is_cancelled(),
        "the fixture cancelled the first caller while owned teardown continued"
    );
    let waiter_host = harness.host.clone();
    let waiter = tokio::spawn(async move { waiter_host.shutdown().await });
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert!(
        !waiter.is_finished(),
        "a later shutdown caller waits for the owned teardown"
    );
    assert!(
        SessionLock::try_acquire(&harness.persistence, &session, "a-rival-writer")
            .expect("try_acquire")
            .is_none(),
        "the owned reaper retains the advisory lock while teardown is blocked"
    );

    drop(held);
    bounded("the waiting shutdown caller", waiter)
        .await
        .expect("waiter task");
    while bounded("the owned reaper's fanout to close", stream.recv())
        .await
        .is_some()
    {}
    assert!(
        bounded("the in-flight command to finish", command)
            .await
            .expect("command task")
            .is_ok(),
        "caller cancellation left the owned driver alive to finish work already in flight"
    );
    bounded("the owned reaper to release its advisory lock", async {
        loop {
            if let Some(lock) =
                SessionLock::try_acquire(&harness.persistence, &session, "a-rival-writer")
                    .expect("try_acquire")
            {
                drop(lock);
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
}

/// Terminal fanout closure reaches the composed attachment even while its
/// attach block is waiting on the log. The producer stops while the driver
/// still owns the session, before a rival can acquire it and change the file.
#[tokio::test]
async fn shutdown_closes_an_attach_block_waiting_on_the_log() {
    let harness = Harness::new(Vec::new());
    let session = harness.create().await;
    let log = harness
        .host
        .local_handles(&session)
        .await
        .expect("live session")
        .log;
    let held = log.lock().await;
    assert!(
        log.try_lock().is_err(),
        "the fixture holds the log before block production starts"
    );
    let mut stream = harness
        .host
        .attach(&[attach_request(&session)])
        .await
        .expect("attach while the log is held");
    assert!(
        tokio::time::timeout(Duration::from_millis(20), stream.recv())
            .await
            .is_err(),
        "the attach producer is parked on the held log before shutdown"
    );
    let parked = park_a_command_on_the_log(&harness, &session).await;
    let shutdown_host = harness.host.clone();
    let shutdown = tokio::spawn(async move { shutdown_host.shutdown().await });
    bounded("shutdown to own the session", async {
        loop {
            if harness
                .host
                .published_directory()
                .await
                .sessions
                .iter()
                .all(|row| !row.live)
            {
                return;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;

    let ended = tokio::time::timeout(Duration::from_millis(100), stream.recv())
        .await
        .expect("shutdown stops the blocked producer before winding the driver down");
    assert!(
        ended.is_none(),
        "an aborted partial attach block ends at EOF"
    );
    assert!(
        !shutdown.is_finished(),
        "the attachment stopped before the held log let driver teardown finish"
    );
    assert!(
        SessionLock::try_acquire(&harness.persistence, &session, "a-rival-writer")
            .expect("try_acquire")
            .is_none(),
        "the driver still owns the advisory lock when block production stops"
    );

    drop(held);
    bounded("the parked command", parked)
        .await
        .expect("command task")
        .expect("the command finished before teardown");
    bounded("host shutdown", shutdown)
        .await
        .expect("shutdown task");
    let rival = SessionLock::try_acquire(&harness.persistence, &session, "a-rival-writer")
        .expect("try_acquire")
        .expect("shutdown released the advisory lock after stopping the block");
    drop(rival);
}

/// The capacity-one block channel can park a producer behind a client that has
/// not read its first frame. Shutdown cancels that send rather than letting the
/// producer resume and finish a stale block after host teardown.
#[tokio::test]
async fn shutdown_cancels_an_attach_block_parked_on_client_backpressure() {
    let harness = Harness::new(Vec::new());
    let session = harness.create().await;
    let mut stream = harness
        .host
        .attach(&[attach_request(&session)])
        .await
        .expect("attach");
    // The producer reads the block off the async threads, fills the
    // channel with State and parks while sending the next frame. Reading
    // here would release the backpressure this test needs, so the test
    // waits until the frame is in the channel.
    bounded("the producer to fill the block channel", async {
        while !stream.block_frame_waiting() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;

    harness.host.shutdown().await;

    let mut partial = Vec::new();
    while let Some(frame) = bounded("the partial block to end", stream.recv()).await {
        partial.push(frame);
    }
    assert!(
        partial
            .iter()
            .any(|frame| matches!(frame, Frame::State { .. })),
        "the fixture filled the capacity-one block channel before shutdown: {partial:?}"
    );
    assert!(
        partial
            .iter()
            .all(|frame| !matches!(frame, Frame::CaughtUp { .. })),
        "the cancelled producer did not resume through client backpressure: {partial:?}"
    );
}

/// Shutdown retains every session owner while commands wait on their logs.
/// Releasing the logs lets those commands finish before queued shutdown runs.
#[tokio::test(start_paused = true)]
async fn shutdown_waits_for_every_driver_blocked_in_a_command() {
    let harness = Harness::new(Vec::new());
    let sessions = [harness.create().await, harness.create().await];
    let mut logs = Vec::new();
    for session in &sessions {
        logs.push(
            harness
                .host
                .local_handles(session)
                .await
                .expect("live session")
                .log,
        );
    }
    let mut held = Vec::new();
    for log in &logs {
        held.push(log.lock().await);
    }
    assert_eq!(
        logs.iter().filter(|log| log.try_lock().is_err()).count(),
        sessions.len(),
        "the fixture did not lock every command's log"
    );
    let mut commands = Vec::new();
    for session in &sessions {
        let command_host = harness.host.clone();
        let command_session = session.clone();
        commands.push(tokio::spawn(async move {
            command_host
                .command(
                    &command_session,
                    Command::Settings(SettingsChange {
                        agent: AgentId::Main,
                        persist: PersistAction::None,
                        axis: SettingsAxis::Thinking(Some(aj_models::ThinkingConfig::High)),
                    }),
                )
                .await
        }));
    }
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        commands
            .iter()
            .filter(|command| !command.is_finished())
            .count(),
        sessions.len(),
        "every held log must wedge its command or the ownership test measures nothing"
    );
    let shutdown_host = harness.host.clone();
    let shutdown = tokio::spawn(async move { shutdown_host.shutdown().await });
    for _ in 0..31 {
        tokio::time::advance(Duration::from_secs(1)).await;
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
    }
    assert!(
        !shutdown.is_finished(),
        "blocked commands retain shutdown ownership"
    );
    assert!(commands.iter().all(|command| !command.is_finished()));
    for session in &sessions {
        assert!(
            SessionLock::try_acquire(&harness.persistence, session, "a-rival-writer")
                .expect("try_acquire")
                .is_none(),
            "a blocked command retains its session lock"
        );
    }

    drop(held);
    for command in commands {
        bounded("the blocked command to finish", command)
            .await
            .expect("command task")
            .expect("in-flight command completes successfully");
    }
    bounded("shutdown to join every session owner", shutdown)
        .await
        .expect("shutdown task");
    for session in &sessions {
        let lock = SessionLock::try_acquire(&harness.persistence, session, "a-rival-writer")
            .expect("try_acquire")
            .expect("completed shutdown released every session lock");
        drop(lock);
    }
}

/// An idle release holds the session map while Release waits behind a command
/// blocked on the log. Shutdown must wait for that real owner to finish before
/// draining the map, closing fanout, and reporting completion.
#[tokio::test(start_paused = true)]
async fn shutdown_waits_for_a_session_map_held_by_idle_release() {
    let harness = Harness::with_idle_grace(
        vec![finalized_text_message("on the record")],
        Duration::ZERO,
    );
    let stuck = harness.create().await;
    let mut client = Client::attach(&harness.host, &stuck).await;
    harness.prompt(&stuck, "make the log durable").await;
    client.pump_until_idle().await;
    drop(client);

    let mut stream = harness
        .host
        .attach(&[])
        .await
        .expect("attach a host-level stream");
    let log = harness
        .host
        .local_handles(&stuck)
        .await
        .expect("live session")
        .log;
    let held = log.lock().await;
    let command_host = harness.host.clone();
    let command_session = stuck.clone();
    let command = tokio::spawn(async move {
        command_host
            .command(
                &command_session,
                Command::Settings(SettingsChange {
                    agent: AgentId::Main,
                    persist: PersistAction::None,
                    axis: SettingsAxis::Thinking(Some(aj_models::ThinkingConfig::High)),
                }),
            )
            .await
    });
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert!(
        !command.is_finished(),
        "the command reached the held log before the release race"
    );

    // A zero idle grace leaves only the sweeper's one-millisecond floor.
    // Sweeps that still remember the old attachment can decline, so advance
    // one tick at a time until a map reader proves a due release has taken the
    // map and queued Release behind the blocked command.
    let mut blocked_probe = None;
    for _ in 0..10 {
        tokio::time::advance(Duration::from_millis(1)).await;
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        let probe_host = harness.host.clone();
        let probe = tokio::spawn(async move { probe_host.published_directory().await });
        tokio::task::yield_now().await;
        if probe.is_finished() {
            probe.await.expect("completed map probe");
            continue;
        }
        blocked_probe = Some(probe);
        break;
    }
    let map_probe = blocked_probe
        .expect("idle release never held the session map, so the race test measures nothing");
    let shutdown_host = harness.host.clone();
    let shutdown = tokio::spawn(async move { shutdown_host.shutdown().await });
    for _ in 0..31 {
        tokio::time::advance(Duration::from_secs(1)).await;
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
    }
    assert!(
        !shutdown.is_finished() && !map_probe.is_finished() && !command.is_finished(),
        "shutdown remains pending while idle release holds the map"
    );
    assert!(
        SessionLock::try_acquire(&harness.persistence, &stuck, "a-rival-writer")
            .expect("try_acquire")
            .is_none(),
        "the map-held session retains its advisory lock"
    );

    drop(held);
    bounded("the blocked command to finish", command)
        .await
        .expect("command task")
        .expect("in-flight command completes successfully");
    bounded("shutdown to finish map-held ownership", shutdown)
        .await
        .expect("shutdown task");
    while bounded(
        "fanout to close after session ownership ends",
        stream.recv(),
    )
    .await
    .is_some()
    {}
    bounded("the idle release to relinquish the map", map_probe)
        .await
        .expect("map probe task");
    let lock = SessionLock::try_acquire(&harness.persistence, &stuck, "a-rival-writer")
        .expect("try_acquire")
        .expect("shutdown joined the session owner and released its advisory lock");
    drop(lock);
}

/// A healthy multi-session host completes teardown without consuming its graces.
#[tokio::test]
async fn shutdown_of_idle_sessions_is_fast_and_releases_every_lock() {
    let harness = Harness::new(Vec::new());
    let mut sessions = Vec::new();
    for _ in 0..16 {
        sessions.push(harness.create().await);
    }
    let began = Instant::now();

    tokio::time::timeout(Duration::from_secs(2), harness.host.shutdown())
        .await
        .expect("healthy shutdown stays well below every grace");

    assert!(
        began.elapsed() < Duration::from_secs(2),
        "graces are ceilings rather than sleeps: {:?}",
        began.elapsed()
    );
    for session in sessions {
        let lock = SessionLock::try_acquire(&harness.persistence, &session, "a-rival-writer")
            .expect("try_acquire")
            .expect("healthy shutdown released every session lock");
        drop(lock);
    }
}

// ---------------------------------------------------------------------------
// 17. Wire round-trip
// ---------------------------------------------------------------------------

/// Every frame the host publishes survives the wire codec byte-identically,
/// on the live path and in a full backfill.
///
/// `Frame`'s serializer validates as it writes: a `MessageEnd` whose message
/// id is not its `entry_id`, or that carries no durability at all, is a hard
/// error rather than a frame with a wrong field. Nothing in this phase
/// serializes a frame, so a host that published one of those would look
/// healthy until a stream writer existed, which is why the check lives here
/// rather than waiting for one.
#[tokio::test]
async fn every_published_frame_round_trips_through_the_wire_codec() {
    let harness = Harness::with_provider(scripted(sub_agent_turn(), 1, Duration::from_millis(5)));
    let session = harness.create().await;
    let mut stream = harness
        .host
        .attach(&[AttachRequest {
            session: session.clone(),
            cursor: None,
        }])
        .await
        .expect("attach");
    let mut frames = frames_until(&mut stream, "caught_up", |frame| {
        matches!(frame, Frame::CaughtUp { .. })
    })
    .await;

    tokio::time::pause();
    harness.prompt(&session, "delegate it").await;
    frames.extend(until_idle(&mut stream).await);
    tokio::time::resume();
    // A settings change as well, for the notice and `state` frames the host
    // synthesizes itself.
    harness
        .host
        .command(
            &session,
            Command::Settings(SettingsChange {
                agent: AgentId::Main,
                persist: PersistAction::None,
                axis: SettingsAxis::Thinking(Some(aj_models::ThinkingConfig::High)),
            }),
        )
        .await
        .expect("thinking change");
    frames.extend(
        frames_until(&mut stream, "the settings state frame", |frame| {
            matches!(frame, Frame::State { .. })
        })
        .await,
    );
    // Include the idle directory after the turn and settings state frames.
    frames.extend(list_publisher_windows(&mut stream).await);

    // The same history as a full backfill: projected `MessageEnd`s, the
    // sub-agent bracketing, and the conclusion sweep behind `caught_up`.
    let mut second = harness
        .host
        .attach(&[AttachRequest {
            session: session.clone(),
            cursor: None,
        }])
        .await
        .expect("re-attach");
    frames.extend(
        frames_until(&mut second, "the backfill's caught_up", |frame| {
            matches!(frame, Frame::CaughtUp { .. })
        })
        .await,
    );
    frames.extend(drained(&mut second));

    let mut durable_messages = 0;
    for frame in &frames {
        durable_messages += placed(std::slice::from_ref(frame))
            .into_iter()
            .filter(|placed| matches!(placed.entry.entry, aj_session::LogEntryKind::Message { .. }))
            .count();
        let json = serde_json::to_string(frame)
            .unwrap_or_else(|err| panic!("the host published a frame the codec rejects: {err}"));
        let decoded: Frame = serde_json::from_str(&json)
            .unwrap_or_else(|err| panic!("a published frame does not decode: {err}\n{json}"));
        let again = serde_json::to_string(&decoded).expect("a decoded frame re-serializes");
        assert_eq!(json, again, "a published frame does not round-trip");
    }

    // The sample is only worth anything if it covered the frame kinds that
    // carry rules of their own.
    assert!(
        frames.len() > 40,
        "the sample is a whole session: {} frames",
        frames.len(),
    );
    assert!(
        durable_messages >= 8,
        "including the durable message frames the codec validates: {durable_messages}",
    );
    for wanted in ["state", "caught_up", "list"] {
        assert!(
            frames.iter().any(|frame| {
                serde_json::to_value(frame).expect("serializes")["kind"] == wanted
            }),
            "the sample covers the {wanted} frame kind",
        );
    }
    harness.host.shutdown().await;
}

/// A real registry-backed restore path, with different recorded axes on the
/// historical and active branches. No inference request is needed to restore it.
async fn branch_restore_harness() -> (Harness, String, String, String) {
    let (harness, session, mut heads) = branch_restore_store("openai").await;
    harness.host.local_handles(&session).await.unwrap();
    (harness, session, heads.remove(0), heads.remove(0))
}

/// The stored session of [`branch_restore_harness`] and a host that has
/// not opened it, with the heads of its two branches. The host's default
/// model is of `default_provider`, which the registry holds only for
/// `openai`.
async fn branch_restore_store(default_provider: &str) -> (Harness, String, Vec<String>) {
    use aj_models::registry::{Catalog, ModelRegistry, OverridesFile, ReasoningOption};
    use aj_models::types::ThinkingLevel;
    let dir = TempDir::new().unwrap();
    let persistence = ProjectSessions::new(dir.path().join("sessions"));
    let auth = AuthStorage::for_test(dir.path().join("auth.json"));
    for name in ["historical", "active"] {
        auth.insert_account(
            "openai",
            name,
            aj_models::auth::AuthCredential::ApiKey {
                key: format!("synthetic-{name}"),
            },
        )
        .await
        .unwrap();
    }
    let mut model = scripted_model_info();
    model.provider = "openai".into();
    model.api = "openai-responses".into();
    model.base_url = "http://127.0.0.1:1".into();
    model.reasoning = true;
    model.reasoning_options = vec![ReasoningOption::Effort {
        values: vec![ThinkingLevel::Off, ThinkingLevel::Low, ThinkingLevel::High],
    }];
    model.supports_verbosity = true;
    model.id = "historical".into();
    let mut active = model.clone();
    active.id = "active".into();
    active.context_window += 1;
    let mut limited = model.clone();
    limited.id = "limited".into();
    limited.reasoning_options = vec![ReasoningOption::Effort {
        values: vec![ThinkingLevel::Low],
    }];
    let catalog = vec![model.clone(), active, limited];
    let registry = Arc::new(ModelRegistry::from_catalog_with_overrides(
        Catalog {
            schema_version: aj_models::registry::CATALOG_SCHEMA_VERSION,
            updated_at: 0,
            source: "fixture".into(),
            models: catalog.clone(),
        },
        OverridesFile { overrides: vec![] },
        "fixture",
    ));
    let mut log = SessionLog::create(&persistence).unwrap();
    log.set_system_prompt("fixture".into()).unwrap();
    let mut heads = Vec::new();
    for (id, thinking, speed, verbosity) in [
        ("historical", "high", "fast", "high"),
        ("active", "low", "standard", "low"),
    ] {
        log.append(
            AgentId::Main,
            aj_session::LogEntryKind::ModelChange {
                provider: "openai".into(),
                model_id: id.to_string(),
                context_window: 0,
            },
        )
        .unwrap();
        log.append(
            AgentId::Main,
            aj_session::LogEntryKind::ThinkingChange {
                level: thinking.to_string(),
            },
        )
        .unwrap();
        log.append(
            AgentId::Main,
            aj_session::LogEntryKind::SpeedChange {
                speed: speed.to_string(),
            },
        )
        .unwrap();
        log.append(
            AgentId::Main,
            aj_session::LogEntryKind::VerbosityChange {
                verbosity: verbosity.to_string(),
            },
        )
        .unwrap();
        log.append(
            AgentId::Main,
            aj_session::LogEntryKind::AccountChange {
                provider: "openai".into(),
                account: Some(id.to_string()),
            },
        )
        .unwrap();
        log.append(
            AgentId::Main,
            aj_session::LogEntryKind::EnvChange {
                env: BTreeMap::from([("KEEP".into(), id.into()), ("REMOVE".into(), id.into())]),
            },
        )
        .unwrap();
        log.append(
            AgentId::Main,
            aj_session::LogEntryKind::Message {
                message: aj_agent::message::AgentMessage::wire(aj_models::types::Message::User(
                    aj_models::types::UserMessage::text(id),
                )),
            },
        )
        .unwrap();
        let mut message = finalized_text_message(id);
        message.provider = "openai".into();
        message.model = id.into();
        message.api = "openai-responses".into();
        log.append(
            AgentId::Main,
            aj_session::LogEntryKind::Message {
                message: aj_agent::message::AgentMessage::wire(
                    aj_models::types::Message::Assistant(message),
                ),
            },
        )
        .unwrap();
        heads.push(log.head().unwrap().clone());
    }
    let session = log.session_id().to_string();
    drop(log);
    model.provider = default_provider.into();
    let bundle = aj_app::model::from_model_info(&auth, model, None).unwrap();
    let config = Arc::new(StdMutex::new(harness_config(&dir)));
    let host = SessionHost::new(HostSetup {
        config: Arc::clone(&config),
        layers: Arc::new(StdMutex::new(ConfigLayers {
            user: Config::default(),
            project: ConfigLayer::default(),
            project_path: None,
            writes: Default::default(),
        })),
        catalog: Arc::new(catalog),
        defaults: RunConfigDefaults::fixed({
            let main = aj_app::session_setup::ModelConfig {
                provider: bundle.provider,
                model_info: bundle.model_info,
                stream_options: bundle.stream_options,
                thinking: None,
                thinking_display: Some(ConfigThinkingDisplay::Detailed),
                speed: None,
                model_key: (default_provider.into(), "historical".into()),
            };
            RunConfigSnapshot {
                oracle: main.clone(),
                main,
                accounts: Default::default(),
                session_id: None,
                tasks_dir: None,
            }
        }),
        restore: Some(aj_app::session_setup::RestoreContext {
            registry,
            auth: auth.clone(),
        }),
        persistence: persistence.clone(),
        auth,
        working_directory: dir.path().to_path_buf(),
        name: None,
        idle_grace: None,
        live_capacity: None,
        list_coalesce: Some(LIST_WINDOW),
    })
    .unwrap();
    let harness = Harness {
        _tasks: RecordedTasks(persistence.clone()),
        _dir: dir,
        persistence,
        config,
        host,
    };
    (harness, session, heads)
}

#[tokio::test]
async fn branch_draft_restores_then_overrides_and_replays_only_on_the_new_path() {
    let (harness, session, historical, original) = branch_restore_harness().await;
    let handles = harness.host.local_handles(&session).await.unwrap();
    assert_eq!(
        handles.run_config.lock().unwrap().settings().model_id,
        "active"
    );
    let before = handles
        .log
        .lock()
        .await
        .all()
        .entries_in_order()
        .into_iter()
        .cloned()
        .collect::<Vec<_>>();
    let changes = aj_wire::BranchChanges {
        settings: SessionSettings {
            model: Some(ModelSelection {
                api: "openai".into(),
                name: "active".into(),
                url: None,
            }),
            verbosity: Some("medium".into()),
            ..Default::default()
        },
        accounts: BTreeMap::from([("openai".into(), None)]),
        env: BTreeMap::from([
            ("REMOVE".into(), None),
            ("EMPTY".into(), Some(String::new())),
        ]),
    };
    harness
        .host
        .command(
            &session,
            Command::Head {
                target: HeadTarget::Entry(historical.clone()),
                changes,
            },
        )
        .await
        .unwrap();
    let settings = handles.run_config.lock().unwrap().settings();
    assert_eq!(settings.model_id, "active");
    assert_eq!(
        settings.thinking, "high",
        "model changes preserve untouched thinking"
    );
    assert_eq!(settings.speed, "fast");
    assert_eq!(settings.verbosity, "medium");
    assert_eq!(settings.thinking_display, "detailed");
    assert!(
        handles
            .run_config
            .lock()
            .unwrap()
            .accounts
            .snapshot()
            .is_empty()
    );
    let new_head = handles.log.lock().await.head().unwrap().clone();
    let expected_env = BTreeMap::from([
        ("KEEP".into(), "historical".into()),
        ("EMPTY".into(), String::new()),
    ]);
    assert_eq!(
        harness.host.environment(&session).await.unwrap(),
        expected_env
    );
    {
        let log = handles.log.lock().await;
        assert_eq!(
            serde_json::to_value(&log.all().entries_in_order()[..before.len()]).unwrap(),
            serde_json::to_value(&before).unwrap()
        );
        let old = log.all().linearize(&original, AgentId::Main).settings();
        assert_eq!(old.thinking.as_deref(), Some("low"));
        assert_eq!(old.accounts["openai"], "active");
        assert_eq!(
            log.len() - before.len(),
            4,
            "only explicit model, verbosity, account and env entries"
        );
    }
    // The entries wait in the branch's draft. The branch's first message
    // stores them with it.
    assert!(
        !harness.stored(&session).to_string().contains(&new_head),
        "the switch stored its entries"
    );
    let first = {
        let mut log = handles.log.lock().await;
        let message = aj_agent::message::AgentMessage::wire(aj_models::types::Message::User(
            aj_models::types::UserMessage::text("on the fork"),
        ));
        let entry = aj_session::LogEntryKind::Message { message };
        log.append(AgentId::Main, entry).unwrap().id
    };
    harness.host.shutdown().await;
    let reopened = SessionLog::resume(&harness.persistence, &session).unwrap();
    assert_eq!(reopened.head(), Some(&first));
    assert_eq!(reopened.all().parent_of(&first), Some(&new_head));
    let replayed = reopened
        .all()
        .linearize(&new_head, AgentId::Main)
        .settings();
    assert_eq!(replayed.model, Some(("openai".into(), "active".into())));
    assert_eq!(replayed.thinking.as_deref(), Some("high"));
    assert_eq!(replayed.speed.as_deref(), Some("fast"));
    assert_eq!(replayed.verbosity.as_deref(), Some("medium"));
    assert!(replayed.accounts.is_empty());
    assert_eq!(reopened.all().session_env(), Some(&expected_env));
}

async fn attached_epoch(host: &SessionHost, session: &str) -> String {
    let mut stream = host
        .attach(&[AttachRequest {
            session: session.into(),
            cursor: None,
        }])
        .await
        .unwrap();
    epoch_of(
        &frames_until(&mut stream, "caught_up", |f| {
            matches!(f, Frame::CaughtUp { .. })
        })
        .await,
    )
}

#[tokio::test]
async fn branch_draft_refusals_leave_live_and_durable_state_unchanged() {
    let (harness, session, historical, original) = branch_restore_harness().await;
    let handles = harness.host.local_handles(&session).await.unwrap();
    queue_follow_up(&handles.journal, AgentId::Main, "keep queued draft").await;
    let queue = serde_json::to_value(queued_messages(&handles.journal, AgentId::Main)).unwrap();
    let epoch = attached_epoch(&harness.host, &session).await;
    let live = handles.run_config.lock().unwrap().clone();
    let before = serde_json::to_value(handles.log.lock().await.all().entries_in_order()).unwrap();
    let env = harness.host.environment(&session).await.unwrap();
    let bad_settings = [
        SessionSettings {
            model: Some(ModelSelection {
                api: "openai".into(),
                name: "limited".into(),
                url: None,
            }),
            ..Default::default()
        },
        SessionSettings {
            model: Some(ModelSelection {
                api: "openai".into(),
                name: "missing".into(),
                url: None,
            }),
            ..Default::default()
        },
        SessionSettings {
            thinking: Some("unknown".into()),
            ..Default::default()
        },
        SessionSettings {
            speed: Some("unknown!".into()),
            ..Default::default()
        },
        SessionSettings {
            verbosity: Some("unknown".into()),
            ..Default::default()
        },
        SessionSettings {
            thinking_display: Some("omitted".into()),
            ..Default::default()
        },
        SessionSettings {
            account: Some(aj_wire::AccountSelection { name: None }),
            ..Default::default()
        },
    ];
    let mut changes: Vec<_> = bad_settings
        .into_iter()
        .map(|settings| aj_wire::BranchChanges {
            settings,
            accounts: BTreeMap::from([("openai".into(), None)]),
            ..Default::default()
        })
        .collect();
    changes.push(aj_wire::BranchChanges {
        accounts: BTreeMap::from([("openai".into(), Some("missing".into()))]),
        ..Default::default()
    });
    changes.push(aj_wire::BranchChanges {
        accounts: BTreeMap::from([("openai".into(), None)]),
        env: BTreeMap::from([("INVALID=KEY".into(), None)]),
        ..Default::default()
    });
    for changes in changes {
        assert!(
            harness
                .host
                .command(
                    &session,
                    Command::Head {
                        target: HeadTarget::Entry(historical.clone()),
                        changes
                    }
                )
                .await
                .is_err()
        );
        let run = handles.run_config.lock().unwrap().clone();
        assert_eq!(run.settings(), live.settings());
        assert_eq!(
            run.accounts.snapshot(),
            BTreeMap::from([("openai".into(), "active".into())])
        );
        assert_eq!(
            run.main.stream_options.resolve_api_key().await.unwrap().key,
            "synthetic-active",
            "installed resolver still follows the live branch"
        );
        assert_eq!(
            live.main
                .stream_options
                .resolve_api_key()
                .await
                .unwrap()
                .key,
            "synthetic-active",
            "previously handed-out resolvers are untouched"
        );
        assert_eq!(handles.log.lock().await.head(), Some(&original));
        assert_eq!(
            serde_json::to_value(handles.log.lock().await.all().entries_in_order()).unwrap(),
            before
        );
        assert_eq!(
            serde_json::to_value(queued_messages(&handles.journal, AgentId::Main)).unwrap(),
            queue
        );
        assert_eq!(harness.host.environment(&session).await.unwrap(), env);
        assert_eq!(attached_epoch(&harness.host, &session).await, epoch);
    }
    harness.host.shutdown().await;
    let reopened = SessionLog::resume(&harness.persistence, &session).unwrap();
    assert_eq!(reopened.head(), Some(&original));
    assert_eq!(
        serde_json::to_value(reopened.all().entries_in_order()).unwrap(),
        before
    );
}

#[tokio::test]
#[cfg_attr(
    not(feature = "slow-tests"),
    ignore = "slow: paced streaming on the successful path"
)]
async fn environment_before_runs_during_a_turn_without_mutating_branch_state() {
    let (harness, session, historical, _) = branch_restore_harness().await;
    let handles = harness.host.local_handles(&session).await.unwrap();
    handles.run_config.lock().unwrap().main.provider = scripted(
        vec![finalized_text_message("a fairly long answer to stream")],
        1,
        Duration::from_millis(20),
    );
    let mut stream = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "hi").await;
    assert!(matches!(
        harness
            .host
            .command(
                &session,
                Command::Head {
                    target: HeadTarget::Entry(historical.clone()),
                    changes: Default::default()
                }
            )
            .await,
        Err(HostError::Conflict { .. })
    ));
    frames_until(&mut stream.stream, "first streamed output", |frame| {
        matches!(frame, Frame::Event { event, .. } if matches!(event.known(), Some(AgentEvent::MessageUpdate { .. })))
    }).await;
    let before = handles.log.lock().await.head().cloned();
    let epoch = attached_epoch(&harness.host, &session).await;
    let env = harness
        .host
        .environment_before(&session, &historical)
        .await
        .unwrap();
    assert_eq!(
        env,
        BTreeMap::from([
            ("KEEP".into(), "historical".into()),
            ("REMOVE".into(), "historical".into()),
        ])
    );
    assert_eq!(handles.log.lock().await.head().cloned(), before);
    assert_eq!(attached_epoch(&harness.host, &session).await, epoch);
    assert_eq!(
        harness.host.environment(&session).await.unwrap()["KEEP"],
        "active"
    );
    let run = handles.run_config.lock().unwrap().clone();
    assert_eq!(run.settings().model_id, "active");
    assert_eq!(
        run.main.stream_options.resolve_api_key().await.unwrap().key,
        "synthetic-active"
    );
    stream.pump_until_idle().await;
    harness.host.shutdown().await;
}

#[tokio::test]
async fn branch_draft_can_override_effort_speed_and_account_without_changing_other_axes() {
    let (harness, session, historical, _) = branch_restore_harness().await;
    let handles = harness.host.local_handles(&session).await.unwrap();
    let baseline_env = harness
        .host
        .environment_before(&session, &historical)
        .await
        .unwrap();
    harness
        .host
        .command(
            &session,
            Command::Head {
                target: HeadTarget::Entry(historical.clone()),
                changes: aj_wire::BranchChanges {
                    settings: SessionSettings {
                        thinking: Some("low".into()),
                        speed: Some("standard".into()),
                        ..Default::default()
                    },
                    accounts: BTreeMap::from([("openai".into(), Some("active".into()))]),
                    ..Default::default()
                },
            },
        )
        .await
        .unwrap();
    let run = handles.run_config.lock().unwrap().clone();
    let settings = run.settings();
    assert_eq!(settings.model_id, "historical");
    assert_eq!(settings.verbosity, "high");
    assert_eq!(settings.thinking_display, "detailed");
    assert_eq!(settings.thinking, "low");
    assert_eq!(settings.speed, "standard");
    assert_eq!(
        aj_models::speed_name(run.main.stream_options.speed.as_ref()),
        "standard"
    );
    assert_eq!(
        run.main.stream_options.resolve_api_key().await.unwrap().key,
        "synthetic-active"
    );
    assert_eq!(
        harness.host.environment(&session).await.unwrap(),
        baseline_env
    );
    // The overrides wait in the branch's draft, which the next switch leaves.
    let count = usize::try_from(handles.log.lock().await.last_seq()).unwrap();
    assert_eq!(handles.log.lock().await.len(), count + 3);
    harness
        .host
        .command(
            &session,
            Command::Head {
                target: HeadTarget::Entry(historical),
                changes: Default::default(),
            },
        )
        .await
        .unwrap();
    let run = handles.run_config.lock().unwrap().clone();
    assert_eq!(run.settings().model_id, "historical");
    assert_eq!(run.settings().thinking, "high");
    assert_eq!(run.settings().speed, "fast");
    assert_eq!(run.settings().verbosity, "high");
    assert_eq!(run.settings().thinking_display, "detailed");
    assert_eq!(run.accounts.get("openai").as_deref(), Some("historical"));
    assert_eq!(
        run.main.stream_options.resolve_api_key().await.unwrap().key,
        "synthetic-historical"
    );
    assert_eq!(
        handles.log.lock().await.len(),
        count,
        "an empty draft appends no overrides"
    );
    harness.host.shutdown().await;
}

#[tokio::test]
async fn branch_empty_commit_keeps_unavailable_model_fallback() {
    let (harness, session, historical, original) = branch_restore_harness().await;
    let handles = harness.host.local_handles(&session).await.unwrap();
    let unavailable = {
        let mut log = handles.log.lock().await;
        log.set_head(historical).unwrap();
        log.append(
            AgentId::Main,
            aj_session::LogEntryKind::ModelChange {
                provider: "openai".into(),
                model_id: "unavailable".into(),
                context_window: 0,
            },
        )
        .unwrap();
        let head = log
            .append(
                AgentId::Main,
                aj_session::LogEntryKind::Message {
                    message: aj_agent::message::AgentMessage::wire(
                        aj_models::types::Message::User(aj_models::types::UserMessage::text(
                            "unavailable",
                        )),
                    ),
                },
            )
            .unwrap()
            .id;
        log.set_head(original).unwrap();
        head
    };
    let count = handles.log.lock().await.len();
    harness
        .host
        .command(
            &session,
            Command::Head {
                target: HeadTarget::Entry(unavailable),
                changes: Default::default(),
            },
        )
        .await
        .unwrap();
    let run = handles.run_config.lock().unwrap().clone();
    assert_eq!(
        run.settings().model_id,
        "active",
        "unavailable recorded model keeps the live bundle"
    );
    assert_eq!(run.settings().thinking, "high");
    assert_eq!(run.accounts.get("openai").as_deref(), Some("historical"));
    assert_eq!(handles.log.lock().await.len(), count);
    let client = Client::attach(&harness.host, &session).await;
    let users = user_branch_settings(&client.chat);
    let recorded = users["unavailable"].as_ref().unwrap();
    assert_eq!(recorded.model.as_ref().unwrap().name, "unavailable");
    assert_eq!(recorded.thinking.as_deref(), Some("high"));
    harness.host.shutdown().await;
}

fn user_branch_settings(chat: &ChatState) -> BTreeMap<String, Option<aj_wire::BranchSettings>> {
    chat.transcript(AgentId::Main)
        .unwrap()
        .entries()
        .iter()
        .filter_map(|entry| match &entry.kind {
            aj_app::chat::EntryKind::User(user) => {
                Some((user.joined_text(), user.branch_settings.clone()))
            }
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn transcript_settings_follow_recorded_messages_live_backfill_and_across_branches() {
    let (harness, session, historical, _) = branch_restore_harness().await;
    let handles = harness.host.local_handles(&session).await.unwrap();
    let mut client = Client::attach(&harness.host, &session).await;
    let users = user_branch_settings(&client.chat);
    assert_eq!(users.len(), 2);
    for (name, thinking, speed) in [
        ("historical", "high", "fast"),
        ("active", "low", "standard"),
    ] {
        let settings = users[name].as_ref().unwrap();
        assert_eq!(settings.model.as_ref().unwrap().name, name);
        assert_eq!(settings.model.as_ref().unwrap().api, "openai");
        assert_eq!(settings.thinking.as_deref(), Some(thinking));
        assert_eq!(settings.speed.as_deref(), Some(speed));
        assert_eq!(settings.accounts["openai"], name);
    }
    let mut scripts = sub_agent_turn();
    scripts[1].provider = "sub-provider".into();
    scripts[1].model = "sub-model".into();
    handles.run_config.lock().unwrap().main.provider = scripted(scripts, 1, Duration::ZERO);
    // What each of the main agent's prompt rows keeps, in order.
    let prompt_rows = |chat: &ChatState| -> Vec<Option<aj_wire::BranchSettings>> {
        let rows = chat.transcript(AgentId::Main).unwrap().entries().iter();
        rows.filter_map(|row| match &row.kind {
            aj_app::chat::EntryKind::User(user) => Some(user.branch_settings.clone()),
            _ => None,
        })
        .collect()
    };
    let prompts_before = prompt_rows(&client.chat).len();
    harness.prompt(&session, "delegate").await;
    let frames = client.pump_until_idle().await;
    assert!(
        stored_messages(&frames)
            .iter()
            .any(|(agent, _)| matches!(agent, AgentId::Sub(_)))
    );
    // The one prompt's row keeps what the branch recorded and nothing
    // else: no environment, no display preference, no capacity.
    let recorded: Vec<_> = prompt_rows(&client.chat)
        .split_off(prompts_before)
        .into_iter()
        .flatten()
        .collect();
    assert_eq!(recorded.len(), 1);
    assert!(!format!("{recorded:?}").contains("KEEP"));
    let live = user_branch_settings(&client.chat);
    assert_eq!(live["delegate"], users["active"]);
    harness
        .host
        .command(
            &session,
            Command::Settings(SettingsChange {
                agent: AgentId::Main,
                persist: PersistAction::None,
                axis: SettingsAxis::Thinking(Some(aj_models::ThinkingConfig::High)),
            }),
        )
        .await
        .unwrap();
    let replay = Client::attach(&harness.host, &session).await;
    assert_eq!(
        user_branch_settings(&replay.chat),
        live,
        "later runtime and sub-agent settings cannot rewrite message context"
    );

    let cursor = client.client.cursor().unwrap();
    harness
        .host
        .command(
            &session,
            Command::Head {
                target: HeadTarget::Entry(historical),
                changes: aj_wire::BranchChanges {
                    settings: SessionSettings {
                        thinking: Some("low".into()),
                        ..Default::default()
                    },
                    accounts: BTreeMap::from([("openai".into(), None)]),
                    env: BTreeMap::from([("KEEP".into(), Some("branch-secret".into()))]),
                },
            },
        )
        .await
        .unwrap();
    client.reattach(&harness.host, cursor).await;
    handles.run_config.lock().unwrap().main.provider =
        scripted(vec![finalized_text_message("replaced")], 1, Duration::ZERO);
    harness.prompt(&session, "replacement").await;
    client.pump_until_idle().await;
    let branched = user_branch_settings(&client.chat);
    assert_eq!(
        branched.len(),
        2,
        "epoch reset drops abandoned messages and their metadata"
    );
    assert_eq!(branched["historical"], users["historical"]);
    let settings = branched["replacement"].as_ref().unwrap();
    assert_eq!(settings.model.as_ref().unwrap().name, "historical");
    assert_eq!(settings.thinking.as_deref(), Some("low"));
    assert_eq!(settings.speed.as_deref(), Some("fast"));
    assert_eq!(settings.verbosity.as_deref(), Some("high"));
    assert!(settings.accounts.is_empty());
    assert!(
        !serde_json::to_string(settings)
            .unwrap()
            .contains("branch-secret")
    );
    let replay = Client::attach(&harness.host, &session).await;
    assert_eq!(user_branch_settings(&replay.chat), branched);
    harness.host.shutdown().await;
}

#[tokio::test]
async fn transcript_settings_keep_unrecorded_axes_unknown_after_materialization() {
    let harness = Harness::new(Vec::new());
    let mut log = SessionLog::create(&harness.persistence).unwrap();
    log.set_system_prompt("old session".into()).unwrap();
    let message = log
        .append(
            AgentId::Main,
            aj_session::LogEntryKind::Message {
                message: aj_agent::message::AgentMessage::wire(aj_models::types::Message::User(
                    aj_models::types::UserMessage::text("old prompt"),
                )),
            },
        )
        .unwrap();
    let session = log.session_id().to_string();
    drop(log);
    let client = Client::attach(&harness.host, &session).await;
    assert_eq!(
        user_branch_settings(&client.chat)["old prompt"],
        Some(aj_wire::BranchSettings::default())
    );
    let handles = harness.host.local_handles(&session).await.unwrap();
    assert_eq!(
        handles.run_config.lock().unwrap().settings().model_id,
        "scripted",
        "a usable runtime does not fill missing historical axes"
    );
    assert!(
        harness
            .host
            .environment_before(&session, &message.id)
            .await
            .unwrap()
            .is_empty()
    );
    harness.host.shutdown().await;
}

/// A child speed edit reaches its next inference without changing the session default.
#[tokio::test]
async fn thread_speed_override_reaches_the_provider_and_stays_thread_local() {
    struct RecordingProvider {
        seen: Arc<StdMutex<Vec<Option<aj_models::types::Speed>>>>,
        inner: Arc<ScriptedProvider>,
    }
    impl aj_models::provider::Provider for RecordingProvider {
        fn stream(
            &self,
            model: &aj_models::registry::ModelInfo,
            context: &aj_models::types::Context,
            options: &aj_models::types::StreamOptions,
        ) -> aj_models::streaming::AssistantMessageEventStream {
            self.seen.lock().unwrap().push(options.speed.clone());
            aj_models::provider::Provider::stream(&*self.inner, model, context, options)
        }
        fn stream_simple(
            &self,
            model: &aj_models::registry::ModelInfo,
            context: &aj_models::types::Context,
            options: &aj_models::types::SimpleStreamOptions,
        ) -> aj_models::streaming::AssistantMessageEventStream {
            self.stream(model, context, &options.base)
        }
    }
    let unsupported = scripted_model_info();
    assert!(unsupported.speed_modes.is_empty());
    let harness = Harness::with_catalog(
        scripted(sub_agent_turn(), 0, Duration::ZERO),
        vec![unsupported],
    );
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    harness.prompt(&session, "delegate it").await;
    client.pump_until_idle().await;
    let handles = harness.host.local_handles(&session).await.unwrap();
    let child = handles
        .registry
        .get(1)
        .expect("completed child remains promptable");
    let seen = Arc::new(StdMutex::new(Vec::new()));
    {
        let mut child = child.lock().await;
        let info = child.model_info();
        child.set_provider(
            Arc::new(RecordingProvider {
                seen: Arc::clone(&seen),
                inner: scripted(
                    vec![finalized_text_message("child reply")],
                    0,
                    Duration::ZERO,
                ),
            }),
            info,
            aj_models::types::StreamOptions {
                speed: Some(aj_models::types::Speed::Standard),
                ..Default::default()
            },
        );
    }
    let outcome = harness
        .host
        .command(
            &session,
            Command::Settings(SettingsChange {
                agent: AgentId::Sub(1),
                persist: PersistAction::None,
                axis: SettingsAxis::Speed(Some(aj_models::types::Speed::Fast)),
            }),
        )
        .await
        .unwrap();
    assert!(matches!(outcome, CommandOutcome::Accepted));
    let frames = frames_until(&mut client.stream, "child speed fallback confirmation", |frame| {
        matches!(frame, Frame::Event { event, .. } if matches!(event.known(),
            Some(AgentEvent::Notice { agent_id: AgentId::Sub(1), text }) if text.contains("does not support fast") && text.contains("Using standard")))
    }).await;
    for frame in frames {
        let _ = client.client.apply(&mut client.chat, frame);
    }
    harness
        .host
        .command(
            &session,
            Command::Prompt {
                agent: AgentId::Sub(1),
                content: vec![UserContent::text("follow up")],
            },
        )
        .await
        .unwrap();
    // A retained child's lifecycle is independent of Main's idle state.
    frames_until(
        &mut client.stream,
        "the child follow-up to finish",
        |frame| {
            matches!(frame, Frame::Event { event, .. } if matches!(event.known(),
            Some(AgentEvent::AgentEnd { agent_id: AgentId::Sub(1), .. })))
        },
    )
    .await;

    assert_eq!(
        *seen.lock().unwrap(),
        vec![Some(aj_models::types::Speed::Fast)]
    );
    {
        let run = handles.run_config.lock().unwrap();
        assert_eq!(run.main.speed, None);
        assert_eq!(run.oracle.speed, None);
    }
    let log = handles.log.lock().await;
    let filter = AgentId::Sub(1);
    let head = log.latest_leaf(filter).expect("child thread has a reply");
    assert_eq!(
        log.all()
            .linearize(&head, filter)
            .settings()
            .speed
            .as_deref(),
        Some("fast")
    );
    drop(log);
    harness.host.shutdown().await;
}

#[tokio::test]
async fn branch_speed_fallback_is_reported_after_the_new_state() {
    let mut run = snapshot(scripted(Vec::new(), 0, Duration::ZERO));
    for model in [&mut run.main, &mut run.oracle] {
        let mut info = (*model.model_info).clone();
        info.api = "openai-responses".into();
        info.provider = "openai".into();
        info.base_url = "https://api.openai.com/v1".into();
        assert!(info.speed_modes.is_empty());
        model.model_key = (info.provider.clone(), info.id.clone());
        model.model_info = Arc::new(info);
    }
    let harness = Harness::with_run_config(run, Vec::new(), None, None);
    let session = harness.create().await;
    let mut client = Client::attach(&harness.host, &session).await;
    let handles = harness.host.local_handles(&session).await.unwrap();
    let head = handles.log.lock().await.head().unwrap().clone();
    harness
        .host
        .command(
            &session,
            Command::Head {
                target: HeadTarget::Entry(head),
                changes: aj_wire::BranchChanges {
                    settings: SessionSettings {
                        speed: Some("ultrafast".into()),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            },
        )
        .await
        .unwrap();
    let frames = frames_until(&mut client.stream, "branch speed fallback", |frame| {
        matches!(frame, Frame::Event { event, .. } if matches!(event.known(),
            Some(AgentEvent::Notice { text, .. }) if text.contains("Oracle:") && text.contains("Using standard")))
    }).await;
    assert!(
        frames
            .iter()
            .any(|frame| matches!(frame, Frame::Reset { .. }))
    );
    assert!(frames.iter().any(
        |frame| matches!(frame, Frame::State { settings, .. } if settings.speed == "ultrafast")
    ));
    harness.host.shutdown().await;
}

/// A long saved session attaches with only its recent tail. Fetching the
/// earlier history in pages yields the transcript one whole-history page
/// does, and a page asked for twice is applied once.
#[tokio::test]
async fn a_fresh_attach_shows_the_tail_and_pages_fill_in_the_earlier_history() {
    use aj_agent::message::AgentMessage;
    use aj_app::test_support::CanonicalEntry;
    use aj_models::types::{AssistantContent, Message, ToolCall, ToolResultMessage, UserMessage};

    let harness = Harness::new(Vec::new());
    let mut log = SessionLog::create(&harness.persistence).unwrap();
    let mut early_head = String::new();
    for turn in 0..200 {
        let call = ToolCall {
            is_raw: false,
            id: format!("call-{turn}"),
            name: "read".into(),
            arguments: serde_json::json!({ "turn": turn }),
        };
        let mut assistant = finalized_text_message("");
        assistant.content = vec![AssistantContent::ToolCall(call)];
        let output = format!("output {turn}");
        for message in [
            Message::User(UserMessage::text(format!("prompt {turn}"))),
            Message::Assistant(assistant),
            Message::ToolResult(ToolResultMessage::text(
                format!("call-{turn}"),
                "read",
                output,
                false,
            )),
        ] {
            let message = AgentMessage::wire(message);
            let entry = aj_session::LogEntryKind::Message { message };
            let appended = log.append(AgentId::Main, entry);
            if turn == 20 {
                early_head = appended.unwrap().id;
            }
        }
        // A background tool's nested call is issued early and answered in
        // the tail, with every turn between them a place to cut a page.
        if [10, 190].contains(&turn) {
            let message = if turn == 10 {
                let mut nested = finalized_text_message("");
                nested.content = vec![AssistantContent::ToolCall(ToolCall {
                    is_raw: false,
                    id: "nested".into(),
                    name: "read".into(),
                    arguments: serde_json::json!({}),
                })];
                Message::Assistant(nested)
            } else {
                Message::ToolResult(ToolResultMessage::text("nested", "read", "found", false))
            };
            let message = AgentMessage::tool_activity("cell".into(), message);
            let entry = aj_session::LogEntryKind::Message { message };
            log.append(AgentId::Main, entry).unwrap();
        }
        // One sub-agent run spans the session: spawned early, with a step
        // in the middle and one in the tail, so its box is on both sides
        // of every page boundary.
        if turn == 10 {
            let anchor = log.head().cloned().unwrap();
            log.append_subagent_spawn(1, anchor, "long task", "agent", None, true, &settings())
                .unwrap();
        }
        if [10, 100, 190].contains(&turn) {
            let step = Message::Assistant(finalized_text_message(&format!("step {turn}")));
            let message = AgentMessage::wire(step);
            let entry = aj_session::LogEntryKind::Message { message };
            log.append(AgentId::Sub(1), entry).unwrap();
        }
    }
    // A second branch forks off turn 20 and is written last but one, so its
    // tip sits at the end of the log, far from the turns before it.
    let main_tip = log.head().cloned().unwrap();
    let mut branch_tip = String::new();
    for (head, message) in [
        (
            early_head,
            Message::User(UserMessage::text("branch prompt")),
        ),
        (main_tip, Message::Assistant(finalized_text_message("on"))),
    ] {
        log.set_head(head.clone()).unwrap();
        let message = AgentMessage::wire(message);
        let entry = aj_session::LogEntryKind::Message { message };
        let appended = log.append(AgentId::Main, entry);
        if branch_tip.is_empty() {
            branch_tip = appended.unwrap().id;
        }
    }
    // The sub-agent's turn ended in the process that ran it.
    log.set_turn(AgentId::Sub(1), aj_session::TurnState::Idle)
        .unwrap();
    let session = log.session_id().to_string();
    drop(log);

    let users = |client: &Client| {
        let state = client.canonical();
        let users = state.agents[0].entries.iter();
        users
            .filter(|entry| matches!(entry, CanonicalEntry::User { .. }))
            .count()
    };
    let (main, sub) = (AgentId::Main, AgentId::Sub(1));
    let mut paged = Client::attach(&harness.host, &session).await;
    let mut whole = Client::attach(&harness.host, &session).await;
    let tail_start = paged.chat.history_start(main);
    assert!(tail_start > 1 && users(&paged) < 200, "only the tail came");
    let tail = paged.canonical();

    // Each agent's history is its own: main pages bring the main transcript
    // and the sub-agent's box, and leave the sub-agent's transcript alone.
    for agent in [main, sub] {
        let page = harness.host.history(&session, agent, tail_start, 4000);
        assert!(
            whole
                .client
                .apply_history(&mut whole.chat, page.await.unwrap())
        );
        while paged.chat.history_start(agent) > 1 {
            let before = paged.chat.history_start(agent);
            let page = harness.host.history(&session, agent, before, 90);
            let page = page.await.unwrap();
            assert!(paged.client.apply_history(&mut paged.chat, page.clone()));
            assert!(!paged.client.apply_history(&mut paged.chat, page));
        }
        if agent == main {
            assert_eq!((whole.chat.history_start(main), users(&whole)), (1, 200));
            assert_eq!(paged.chat.history_start(sub), tail_start);
            let steps = serde_json::to_string(&paged.canonical().agent(sub).unwrap().entries);
            // Steps 100 and 190 are in the tail. Step 10 is not.
            assert_eq!(steps.unwrap().matches("step 1").count(), 2);
        }
    }
    assert_ne!(paged.canonical(), tail);
    assert_eq!(paged.canonical(), whole.canonical());

    // The run has one box, where it was spawned, and its steps in order.
    let state = paged.canonical();
    let main = &state.agents[0].entries;
    // The nested call is one finished cell, where it was issued.
    let nested: Vec<_> = main
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| match entry {
            CanonicalEntry::Tool {
                call_id, status, ..
            } if call_id == "nested" => Some((index, format!("{status:?}"))),
            _ => None,
        })
        .collect();
    let prompts_before = main[..nested[0].0].iter();
    let prompts_before = prompts_before.filter(|e| matches!(e, CanonicalEntry::User { .. }));
    assert_eq!(nested.len(), 1, "{nested:?}");
    let done = "Done { is_error: false }";
    assert_eq!((nested[0].1.as_str(), prompts_before.count()), (done, 11));
    let boxes = main.iter().enumerate();
    let boxes: Vec<usize> = boxes
        .filter(|(_, entry)| matches!(entry, CanonicalEntry::SubAgent { child: 1, .. }))
        .map(|(index, _)| index)
        .collect();
    let users_before = main[..boxes[0]].iter();
    let users_before = users_before.filter(|entry| matches!(entry, CanonicalEntry::User { .. }));
    assert_eq!((boxes.len(), users_before.count()), (1, 11));
    let steps = serde_json::to_string(&state.agent(AgentId::Sub(1)).unwrap().entries).unwrap();
    let at = |step| steps.find(step).unwrap();
    assert!(at("step 10") < at("step 100") && at("step 100") < at("step 190"));
    assert_eq!(steps.matches("step 1").count(), 3);

    // A switch to the other branch shows that branch's own recent turns,
    // wherever in the log they are, not the entries nearest its tip.
    let head = Command::Head {
        changes: Default::default(),
        target: HeadTarget::Entry(branch_tip),
    };
    harness.host.command(&session, head).await.expect("switch");
    let branch = Client::attach(&harness.host, &session).await;
    assert_eq!(users(&branch), 22, "turns 0 to 20 and the branch prompt");
    assert_eq!(branch.chat.history_start(AgentId::Main), 1);
}

/// What the provider is asked after a session is reopened is the session's
/// whole context: the last compaction's summary and retained prompts, then
/// every turn since with each tool call answered by its own result, the
/// interrupted call marked as such, and the new prompt. The compaction is
/// older than what a SQLite session loads for display.
#[tokio::test]
async fn a_reopened_session_sends_the_model_its_whole_context() {
    use aj_agent::message::AgentMessage;
    use aj_models::types::{AssistantContent, Message, ToolCall, ToolResultMessage, UserMessage};

    let call = |id: String| {
        let mut assistant = finalized_text_message("");
        assistant.content = vec![AssistantContent::ToolCall(ToolCall {
            is_raw: false,
            id,
            name: "read".into(),
            arguments: serde_json::json!({}),
        })];
        Message::Assistant(assistant)
    };
    let turn_lines = |turn: usize| {
        [
            format!("user: prompt {turn}"),
            format!("call call-{turn}"),
            format!("result call-{turn}: output {turn}"),
        ]
    };
    let mut expected: Vec<String> = ["retained:", "user: prompt 3", "summary"]
        .map(String::from)
        .to_vec();
    expected.extend((100..300).flat_map(turn_lines));
    expected.extend(
        [
            "call dangling",
            "result dangling: interrupted",
            "user: next",
        ]
        .map(String::from),
    );

    {
        let answer = vec![finalized_text_message("answer")];
        let (harness, provider) = goals::recorded(answer);
        let mut log = SessionLog::create(&harness.persistence).unwrap();
        let add = |log: &mut SessionLog, message| {
            let message = AgentMessage::wire(message);
            let entry = aj_session::LogEntryKind::Message { message };
            let appended = log.append(AgentId::Main, entry);
            appended.unwrap().id
        };
        let mut prompts = Vec::new();
        for turn in 0..300 {
            let id = format!("call-{turn}");
            let output = format!("output {turn}");
            let prompt = Message::User(UserMessage::text(format!("prompt {turn}")));
            prompts.push(add(&mut log, prompt));
            add(&mut log, call(id.clone()));
            let result = ToolResultMessage::text(id, "read", output, false);
            add(&mut log, Message::ToolResult(result));
            if turn == 250 {
                let (kept, retained) = (prompts[100].clone(), vec![prompts[3].clone()]);
                let filter = AgentId::Main;
                let usage = Default::default();
                log.append_compaction(
                    filter,
                    "SUMMARY".into(),
                    kept,
                    retained,
                    1,
                    None,
                    None,
                    usage,
                )
                .unwrap();
            }
        }
        add(&mut log, call("dangling".into()));
        let session = log.session_id().to_string();
        drop(log);

        let mut client = Client::attach(&harness.host, &session).await;
        harness.prompt(&session, "next").await;
        client.pump_until_idle().await;
        let contexts = provider.contexts.lock().unwrap().clone();
        let text = |content: &[UserContent]| -> String {
            let texts = content.iter().map(|part| match part {
                UserContent::Text(text) => text.text.as_str(),
                UserContent::Image(_) => "image",
            });
            texts.collect()
        };
        let request = contexts.last().expect("a request").messages.iter();
        let request: Vec<String> = request
            .map(|message| match message {
                Message::User(user) => match text(&user.content) {
                    text if text.contains("SUMMARY") => "summary".into(),
                    text if text.starts_with("The following user messages are retained") => {
                        "retained:".into()
                    }
                    text => format!("user: {text}"),
                },
                Message::Assistant(assistant) => {
                    let parts = assistant.content.iter().map(|part| match part {
                        AssistantContent::ToolCall(call) => format!("call {}", call.id),
                        AssistantContent::Text(text) => format!("assistant: {}", text.text),
                        AssistantContent::Thinking(_) => "thinking".into(),
                    });
                    parts.collect::<Vec<_>>().join(" + ")
                }
                Message::ToolResult(result) if result.tool_call_id == "dangling" => {
                    assert!(result.is_error);
                    "result dangling: interrupted".into()
                }
                Message::ToolResult(result) => {
                    format!("result {}: {}", result.tool_call_id, text(&result.content))
                }
            })
            .collect();
        let first_difference = request.iter().zip(&expected).position(|(a, b)| a != b);
        assert!(
            request == expected,
            "{} messages for {}, first difference at {first_difference:?}: {:?}",
            request.len(),
            expected.len(),
            first_difference.map(|at| (&request[at], &expected[at])),
        );
        harness.host.shutdown().await;
        // Only the interrupted call was answered on its behalf. The old
        // calls, which a SQLite reopen leaves in the store, were not.
        let stored = harness.persistence.read_entries(&session).unwrap();
        let synthesized = stored.iter().filter(|entry| match &entry.entry {
            aj_session::LogEntryKind::Message { message } => matches!(
                message.as_stored_wire(),
                Some(Message::ToolResult(result)) if result.is_error
            ),
            _ => false,
        });
        assert_eq!(synthesized.count(), 1);
    }
}
