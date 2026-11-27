//! The list refresh's I/O budget: a refresh touches no filesystem, and an
//! enumeration reads directories and catalog metadata, not transcripts.
//!
//! One test, in its own binary, because the oracle is this process's
//! cumulative read counter and any other test running beside it would show up
//! in the same number.
//!
//! What the budgets catch is a directory that goes back to the store for what
//! the host already holds, or that reads a log to produce a row. This is the
//! only test that can: the answers are correct either way, only the reads
//! differ, and the unit tests over the caching layer can only pin that it
//! honours the live set it is handed, not that the host hands it one.
//!
//! The read counter cannot see the other half of the contract. A directory
//! read and a `stat` transfer no bytes, so a refresh that enumerates the store
//! on every tick stays inside a byte budget, which is why the enumeration
//! counts are asserted beside it. Both of them: an enumeration point reads the
//! store's directory and the `meta/` one holding the tag sidecars, and a
//! refresh that went looking for labels would transfer no bytes either.

#![cfg(target_os = "linux")]

use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use aj_agent::events::AgentId;
use aj_app::host::{Command, HostSetup, SessionHost};
use aj_app::session_setup::{RunConfigDefaults, RunConfigSnapshot};
use aj_app::settings::ConfigLayers;
use aj_app::test_support::{finalized_text_message, scripted_model_info};
use aj_conf::{Config, ConfigLayer};
use aj_models::auth::AuthStorage;
use aj_models::scripted::{ExhaustedBehavior, ScriptedProvider};
use aj_models::types::UserContent;
use aj_session::ProjectSessions;
use tempfile::TempDir;

/// Cold logs in the store. Enough that re-reading them is unmistakable next to
/// the budgets below, few enough that writing them costs nothing.
const COLD_LOGS: usize = 100;

/// Bytes each cold log holds. Reading the logs would cost 1.6 MB per pass.
const LOG_BYTES: usize = 16 * 1024;

/// What one streaming turn's worth of refreshes may read.
///
/// Honouring the contract measures ~112 bytes for the whole turn (reading
/// `/proc/self/io` itself, nothing else), while reading the logs costs
/// megabytes. The budget is well clear of either end, so the test fails on a
/// regression rather than on runtime or filesystem noise.
const BUDGET: u64 = 16 * 1024;

/// What composing a host over `COLD_LOGS` logs may read. Listing is a
/// names-and-stats operation, so startup has the same byte budget as a refresh.
const STARTUP_BUDGET: u64 = BUDGET;

/// The sidecar axes an enumeration lists: labels and archived bits, one
/// `readdir` of `meta/` each. What the assertions below are about is that the
/// count is per axis and never per session, so it moves when an
/// axis is added and not otherwise.
const SIDECAR_AXES: u64 = 2;

/// This process's cumulative read bytes, `rchar` from `/proc/self/io`. Counts
/// every read that reached a file descriptor, page cache or not.
fn read_bytes() -> u64 {
    std::fs::read_to_string("/proc/self/io")
        .expect("this process's io counters")
        .lines()
        .find_map(|line| line.strip_prefix("rchar: "))
        .expect("an rchar line")
        .trim()
        .parse()
        .expect("a byte count")
}

/// Write `COLD_LOGS` validly named logs nothing will ever materialize. Their
/// deliberately malformed contents make the test detect a format gate as well
/// as an accidental content read.
fn seed_cold_logs(sessions_dir: &std::path::Path) {
    let body = vec![0xff; LOG_BYTES];
    // Every session ever minted has a lock file, and a released one carries no
    // holder record, so this is the shape the lock sweep meets on a settled
    // store: a dense directory, a stat each, and nothing to probe. Without
    // these files the sweep would find an empty directory and the probe count
    // below would be zero whatever the filter did.
    let locks = sessions_dir.join("locks");
    std::fs::create_dir_all(&locks).expect("locks dir");
    for i in 0..COLD_LOGS {
        std::fs::write(
            sessions_dir.join(format!("2020-01-01-00-00-00-{i:03}.jsonl")),
            &body,
        )
        .expect("write a cold log");
        std::fs::write(locks.join(format!("2020-01-01-00-00-00-{i:03}.lock")), b"")
            .expect("write a released lock file");
    }
}

fn setup(dir: &TempDir, persistence: &ProjectSessions) -> HostSetup {
    let provider = Arc::new(
        ScriptedProvider::from_messages(
            // Long and slow, so the turn spans many coalescing ticks.
            vec![finalized_text_message(
                &"a slowly streamed answer ".repeat(40),
            )],
            1,
            Duration::from_millis(4),
        )
        .on_exhausted(ExhaustedBehavior::Panic),
    );
    HostSetup {
        config: Arc::new(StdMutex::new(Config::default())),
        layers: Arc::new(StdMutex::new(ConfigLayers {
            user: Config::default(),
            project: ConfigLayer::default(),
            project_path: None,
            writes: Default::default(),
        })),
        catalog: Arc::new(Vec::new()),
        defaults: RunConfigDefaults::fixed({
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
        }),
        restore: None,
        persistence: persistence.clone(),
        auth: AuthStorage::new(dir.path().join("auth.json")),
        working_directory: dir.path().to_path_buf(),
        name: None,
        idle_grace: None,
        live_capacity: None,
        list_coalesce: None,
    }
}

/// Both halves of the directory's I/O contract, in one test because the
/// oracle is a process-wide counter and two tests would run concurrently.
///
/// Composing a host enumerates its store, before the shell paints anything.
/// That enumeration may not open a log: a row's stamp comes from the `stat`,
/// and it carries no position at all. The failure this pins is not
/// subtle in the wild, deriving each cold row's `last_seq` means parsing every
/// log in the store, which on a real one is a multi-second, multi-gigabyte
/// read before first paint.
///
/// Then a streaming turn with explicit listings throughout. Durable appends
/// and working-state changes also wake the coalesced publisher. Those refreshes
/// must touch no filesystem at all: the live session's state comes from the
/// host, and the store's cold half is served from the cache the last
/// enumeration point left.
#[tokio::test]
async fn the_directory_opens_no_logs_at_startup_or_during_refresh() {
    jsonl_directory_io().await;
    sqlite_directory_io().await;
}

async fn jsonl_directory_io() {
    let dir = TempDir::new().expect("tempdir");
    let sessions_dir = dir.path().join("sessions");
    std::fs::create_dir_all(&sessions_dir).expect("sessions dir");
    seed_cold_logs(&sessions_dir);
    let persistence = ProjectSessions::new(sessions_dir);
    // Everything the composition needs is built before the window opens, so
    // what it measures is the enumeration and nothing around it.
    let setup = setup(&dir, &persistence);

    let before = read_bytes();
    let host = SessionHost::new(setup).expect("host");
    let composed = read_bytes() - before;
    // Asserted beside the bytes because a directory read and a `stat` transfer
    // none: a startup that enumerated once per session, rather than once, would
    // sit inside the budget below.
    assert_eq!(
        host.store_directory_reads(),
        1,
        "composing a host is one enumeration point",
    );
    assert_eq!(
        host.store_sidecar_directory_reads(),
        SIDECAR_AXES,
        "which lists the sidecar directory once per axis and no more",
    );
    assert_eq!(
        host.store_lock_directory_reads(),
        1,
        "and reads the lock directory once, not once per session",
    );
    assert_eq!(
        host.store_lock_probes(),
        0,
        "a store whose sessions nobody holds is swept without a probe: all \
         {COLD_LOGS} lock files are there and none carries a holder record",
    );

    let listed = host.sessions().await.expect("sessions").sessions;
    assert_eq!(
        listed.len(),
        COLD_LOGS,
        "the store's logs are all in the listing",
    );
    assert!(
        listed.iter().all(|row| !row.live && row.last_seq.is_none()),
        "and every one of them is a cold row with no position",
    );
    assert!(
        composed < STARTUP_BUDGET,
        "composing a host over {COLD_LOGS} logs of {LOG_BYTES} bytes read \
         {composed} bytes, budget {STARTUP_BUDGET}: startup is reading logs, \
         not enumerating them",
    );

    // Materialize before the second window: building a session reads context
    // files and skills, a one-off cost the refresh budget is not about.
    let session = host.create().await.expect("create");
    host.sessions().await.expect("sessions");

    // Materialization is complete. Script and publisher timers can advance
    // virtually while every listing and process I/O counter stays real.
    tokio::time::pause();
    let before = read_bytes();
    let builds = host.list_builds();
    let enumerations = host.store_directory_reads();
    let sidecar_enumerations = host.store_sidecar_directory_reads();
    let lock_enumerations = host.store_lock_directory_reads();
    let lock_probes = host.store_lock_probes();
    // Every explicit listing below is an enumeration point, so the count is
    // attributable: what must not appear in it is a refresh.
    let mut polls = 0_u64;
    host.command(
        &session,
        Command::Prompt {
            agent: AgentId::Main,
            content: vec![UserContent::text("go")],
        },
    )
    .await
    .expect("prompt");
    // Polling the host is itself a refresh, so the wait does not understate
    // what a turn's refreshes cost.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        polls += 1;
        let working = host
            .sessions()
            .await
            .expect("sessions")
            .sessions
            .iter()
            .any(|entry| entry.id == session && entry.working);
        if !working {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the turn never ended"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let read = read_bytes() - before;
    let enumerated = host.store_directory_reads() - enumerations;
    let sidecars_enumerated = host.store_sidecar_directory_reads() - sidecar_enumerations;
    let locks_enumerated = host.store_lock_directory_reads() - lock_enumerations;
    let probed = host.store_lock_probes() - lock_probes;
    assert!(polls > 1, "the measurement spans multiple live refreshes");
    assert!(
        host.list_builds() > builds,
        "the publisher ran during the measured turn"
    );
    tokio::time::resume();
    host.shutdown().await;

    // The live session is in the database, so each explicit listing reads
    // its catalog pages, as in `sqlite_directory_io`. Reading the cold logs
    // even once per listing would exceed this bound by 25 times.
    let budget = polls * 4 * u64::try_from(LOG_BYTES).unwrap();
    assert!(
        read < budget,
        "a turn's refreshes read {read} bytes over a store of {COLD_LOGS} logs, \
         budget {budget}: the refresh is going back to the store for what the \
         host already holds",
    );
    assert_eq!(
        enumerated, polls,
        "the host read its directory {enumerated} times over {polls} explicit \
         listings: the refresh is enumerating the store",
    );
    assert_eq!(
        sidecars_enumerated,
        polls * SIDECAR_AXES,
        "the host listed the sidecar directory {sidecars_enumerated} times over \
         {polls} explicit listings of {SIDECAR_AXES} axes: the refresh is going \
         after the sidecars",
    );
    assert_eq!(
        locks_enumerated, polls,
        "the host read the lock directory {locks_enumerated} times over {polls} \
         explicit listings: the refresh is sweeping the locks",
    );
    assert_eq!(
        probed, 0,
        "the host probed {probed} locks over {polls} listings of a store nobody \
         else holds: the record filter is not filtering",
    );
}

/// SQLite enumeration reads catalog pages. Measure it separately from automatic
/// refreshes, which must still do no I/O. Streaming deltas in the latter window
/// avoid counting the database reads required by the turn's durable appends.
async fn sqlite_directory_io() {
    use aj_agent::message::AgentMessage;
    use aj_models::types::{Message, UserMessage};
    use aj_session::{LogEntryKind, SessionLog};

    let dir = TempDir::new().unwrap();
    let persistence = ProjectSessions::new(dir.path().join("sessions"));
    for _ in 0..COLD_LOGS {
        let message = AgentMessage::wire(Message::User(UserMessage::text("x".repeat(LOG_BYTES))));
        SessionLog::create(&persistence)
            .unwrap()
            .append(AgentId::Main, LogEntryKind::Message { message })
            .unwrap();
    }
    let metadata = persistence.list_sessions().unwrap();
    assert_eq!(metadata.len(), COLD_LOGS);
    // The store holds every payload, so a read of the transcripts would
    // show in the byte counts below.
    let database = persistence.sqlite_path();
    let stored: u64 = ["", "-wal"]
        .iter()
        .filter_map(|suffix| std::fs::metadata(format!("{}{suffix}", database.display())).ok())
        .map(|file| file.len())
        .sum();
    let payload_bytes = u64::try_from(LOG_BYTES).unwrap();
    assert!(stored > u64::try_from(COLD_LOGS).unwrap() * payload_bytes);
    let mut setup = setup(&dir, &persistence);
    setup.list_coalesce = Some(Duration::from_millis(20));
    let before = read_bytes();
    let host = SessionHost::new(setup).unwrap();
    let startup = read_bytes() - before;
    // Schema and catalog pages fit here. Reading the fixture's transcript
    // payloads would exceed this bound by at least 25 times.
    let catalog_budget = 4 * payload_bytes;
    assert!(startup < catalog_budget, "startup read {startup} bytes");
    let before = read_bytes();
    let listed = host.sessions().await.unwrap().sessions;
    let enumerated = read_bytes() - before;
    assert_eq!(listed.len(), COLD_LOGS);
    assert!(listed.iter().all(|row| !row.live && row.last_seq.is_none()));
    assert!(
        enumerated < catalog_budget,
        "listing read {enumerated} bytes"
    );

    let session = host.create().await.unwrap();
    tokio::time::pause();
    host.command(
        &session,
        Command::Prompt {
            agent: AgentId::Main,
            content: vec![UserContent::text("go")],
        },
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        host.sessions()
            .await
            .unwrap()
            .sessions
            .iter()
            .any(|row| row.id == session && row.working)
    );
    let builds = host.list_builds();
    let directories = host.store_directory_reads();
    let sidecars = host.store_sidecar_directory_reads();
    let locks = host.store_lock_directory_reads();
    let before = read_bytes();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let refreshed = read_bytes() - before;
    assert!(
        host.list_builds() > builds,
        "the publisher ran in the measured window"
    );
    assert_eq!(host.store_directory_reads(), directories);
    assert_eq!(host.store_sidecar_directory_reads(), sidecars);
    assert_eq!(host.store_lock_directory_reads(), locks);
    assert!(
        refreshed < BUDGET,
        "automatic refreshes read {refreshed} bytes"
    );
    assert!(
        host.sessions()
            .await
            .unwrap()
            .sessions
            .iter()
            .any(|row| row.id == session && row.working),
        "the measurement excluded the final durable append"
    );
    tokio::time::resume();
    host.shutdown().await;
}
