//! Frontend-agnostic application logic for the `aj` binary, kept independent of
//! the TUI backend.
//!
//! This crate holds everything a terminal frontend for the agent needs that is
//! not tied to a specific TUI backend: the CLI surface, model selection, the
//! session composition root, the turn driver, keybinding data, and the
//! non-interactive subcommand entry points. The binary supplies the
//! rendering.
//!
//! Invariant: `aj-app` must never depend on the `vaxis` TUI backend or directly
//! own an HTTP transport dependency. Those constraints keep the core independent
//! of its frontends. CI enforces them with `scripts/check-no-tui-dep.sh` and
//! `scripts/check-no-http-dep.sh`.

use aj_agent::TaskRegistry;
use aj_agent::events::AgentId;
use aj_conf::Config;
use aj_session::ProjectSessions;
use anyhow::Result;

pub mod actions;
pub mod auth;
pub mod chat;
pub mod cli;
pub mod client;
pub mod clipboard;
pub mod commands;
pub mod compact_sessions;
pub mod compaction;
pub mod composer;
pub mod directory;
pub mod export;
pub mod footer;
pub mod host;
pub mod keybindings;
pub mod markdown;
pub mod model;
pub mod notices;
pub mod oracle;
pub mod outbound;
pub mod prompt_history;
pub mod recovery;
pub mod scripted;
pub mod session;
pub mod session_info;
pub mod session_preview;
pub mod session_setup;
pub mod settings;
pub mod shutdown;
pub mod system_prompt;
pub mod theme;
pub mod tmux;
pub mod turn;
pub mod usage;

#[cfg(any(test, feature = "test-support"))]
pub mod test_support;

pub use system_prompt::SYSTEM_PROMPT;

/// Display version: the Cargo version and Git's `HEAD` at build time, as in
/// `0.1.0 (8cff8cc1abcd)`. Uncommitted changes are not reported. The
/// revision is `unknown` when Git can't resolve `HEAD`.
pub const VERSION: &str = env!("AJ_VERSION");

/// Let go of a session's background tasks: cancel the task tree and drop
/// the drivers. Nothing is waited for. The caller has closed the session's
/// journal, so nothing a driver still does reaches the store. A recorded
/// task keeps running under its record.
pub(crate) fn drop_background_tasks(registry: &TaskRegistry) {
    registry.shutdown();
    registry.abort_drivers();
}

/// List the launch project's threads, with addresses valid across the store.
pub fn handle_list_threads(full: bool) -> Result<()> {
    for line in thread_listing(&current_project_persistence()?, full)? {
        println!("{line}");
    }
    Ok(())
}

/// Compose the global session store with the current project's legacy bucket.
/// Existing bucket identities remain stable across explicit JSONL migration.
pub fn current_project_persistence() -> Result<ProjectSessions> {
    project_persistence(Config::get_sessions_dir_path()?)
}

/// The current project's sessions in the shared database, with
/// `sessions_dir` as its legacy JSONL and writer-lock directory.
fn project_persistence(sessions_dir: std::path::PathBuf) -> Result<ProjectSessions> {
    Ok(ProjectSessions::for_project(
        Config::session_database_path()?,
        sessions_dir,
        Config::project_id()?,
    ))
}

/// Explicit, offline migration. This never opens an agent or runs recovery
/// actions. The session store owns validation, locking, and atomic import.
pub fn handle_migrate_session(session_id: Option<&str>, dry_run: bool) -> Result<()> {
    if let Some(id) = session_id {
        let store = project_persistence(Config::sessions_dir_path()?)?;
        let (result, imported_id) = if dry_run {
            (store.check_jsonl_migration(id)?, None)
        } else {
            store.migrate_jsonl_with_id(id)?
        };
        let target = imported_id.map_or_else(String::new, |id| format!(" as {id}"));
        println!("{id}: {result}{target}. Source files were left unchanged.");
        return Ok(());
    }
    let (mut imported, mut already, mut planned, mut failed) = (0, 0, 0, 0);
    aj_session::migrate_all_jsonl(
        &Config::session_database_path()?,
        &Config::sessions_root_path()?,
        dry_run,
        |report| {
            let subject = match report.session_id {
                Some(id) => format!("{}/{id}", report.project_id),
                None => report.project_id,
            };
            match report.result {
                Ok(result) => {
                    match result {
                        aj_session::MigrationResult::Imported => imported += 1,
                        aj_session::MigrationResult::AlreadyImported => already += 1,
                        aj_session::MigrationResult::WouldImport => planned += 1,
                    }
                    let target = report
                        .imported_id
                        .map_or_else(String::new, |id| format!(" as {id}"));
                    println!("{subject}: {result}{target}");
                }
                Err(error) => {
                    failed += 1;
                    println!("{subject}: failed: {error}");
                }
            }
        },
    )?;
    println!(
        "{imported} imported, {already} already imported, {planned} would import, {failed} failed. Source files were left unchanged."
    );
    anyhow::ensure!(failed == 0, "{failed} migration checks or imports failed");
    Ok(())
}

pub fn handle_export_session(session_id: &str, directory: &std::path::Path) -> Result<()> {
    let store = project_persistence(Config::sessions_dir_path()?)?
        .owning_project(session_id)?
        .ok_or_else(|| aj_session::SessionError::NotStored(session_id.into()))?;
    let path = store.export_jsonl(session_id, directory)?;
    println!("{session_id}: exported to {}", path.display());
    Ok(())
}

pub fn handle_import_session(file: &std::path::Path) -> Result<()> {
    let store = project_persistence(Config::sessions_dir_path()?)?;
    let id = store.import_jsonl(file)?;
    println!("{id}: imported into SQLite. The source file was left unchanged.");
    Ok(())
}

/// Report storage problems in the global session database, then the
/// commands it records as running. Exits nonzero when it finds a problem.
/// A task record is not one. Changes nothing.
pub fn handle_doctor() -> Result<()> {
    let store = project_persistence(Config::sessions_dir_path()?)?;
    let database = store.sqlite_path();
    let Some(problems) = store.check_database()? else {
        println!("{}: no session database yet", database.display());
        return Ok(());
    };
    for problem in &problems {
        println!("{problem}");
    }
    // A database with a problem may not be readable this far.
    match task_records_report(&store) {
        Ok(lines) => lines.iter().for_each(|line| println!("{line}")),
        Err(error) => println!("task records: could not be read: {error:#}"),
    }
    anyhow::ensure!(
        problems.is_empty(),
        "{}: {} problems found",
        database.display(),
        problems.len()
    );
    println!("{}: ok", database.display());
    Ok(())
}

/// The lines `doctor` prints for the commands `persistence`'s database
/// records as running, in every project and session: a count, then one
/// line a command with its session, the agent that started it, its task
/// id, its pid and start time, whether that process is still running, and
/// the command.
///
/// A process is the command's when it has the recorded pid, leads its
/// process group and started at the recorded time, which is the check a
/// host makes before it watches or signals one. A row whose process is not
/// running is one the next open of its session settles.
///
/// Separate from the printing so the store's answer is what a test reads.
pub fn task_records_report(persistence: &ProjectSessions) -> Result<Vec<String>> {
    /// How much of a command a line shows.
    const SHOWN: usize = 80;
    let commands = persistence.task_records()?;
    let mut lines = vec![format!("task records: {}", commands.len())];
    for (project, session, task) in commands {
        let agent = match task.owner {
            AgentId::Main => "main".to_string(),
            AgentId::Sub(n) => format!("sub {n}"),
        };
        let process = aj_tools::tools::bash::DetachedProcess {
            pid: task.pid,
            start_time: task.process_start,
            output_path: task.output_path,
            exit_path: task.exit_path,
        };
        let state = if process.alive() {
            "running"
        } else {
            "not running"
        };
        let command: String = task
            .command
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let command = match command.char_indices().nth(SHOWN) {
            Some((cut, _)) => format!("{}...", &command[..cut]),
            None => command,
        };
        lines.push(format!(
            "  {project}/{session}  {agent}  task #{}  pid {}  started {}  {state}  {command}",
            task.id,
            task.pid,
            task.started_at.format("%Y-%m-%dT%H:%M:%SZ"),
        ));
    }
    Ok(lines)
}

fn thread_listing(persistence: &ProjectSessions, full: bool) -> Result<Vec<String>> {
    let mut groups = persistence.host_listing()?;
    // Hidden projects still participate in suffix resolution by continue.
    let labels = (!full).then(|| {
        directory::ThreadLabels::from_ids(
            groups
                .iter()
                .flat_map(|(_, _, threads)| threads.iter().map(|t| t.id)),
        )
    });
    groups.retain(|(project, _, _)| project == persistence.project_id());
    if groups.is_empty() {
        return Ok(vec!["No sessions found for this project.".into()]);
    }
    groups.sort_by(|(_, a, _), (_, b, _)| {
        aj_session::newest_session_first(&a.metadata.session_id, &b.metadata.session_id)
    });
    let mut lines = Vec::new();
    for (_, session, threads) in groups {
        if !lines.is_empty() {
            lines.push(String::new());
        }
        let id = session.metadata.session_id;
        let created = aj_session::session_created_at(&id).unwrap_or(session.metadata.modified_at);
        let mut header = created.format("%Y-%m-%d %H:%M:%S").to_string();
        if full {
            header.push_str("  ");
            header.push_str(&id);
        }
        lines.push(listing_row(header, session.tag, session.archived));
        for thread in threads {
            let id = match &labels {
                Some(labels) => labels.label(thread.id),
                None => thread.id.to_string(),
            };
            lines.push(listing_row(format!("  {id}"), thread.tag, thread.archived));
        }
    }
    Ok(lines)
}

fn listing_row(mut row: String, tag: Option<String>, archived: bool) -> String {
    if let Some(tag) = tag {
        row.push_str("  ");
        row.push_str(&tag);
    }
    if archived {
        row.push_str(" [archived]");
    }
    row
}

/// `aj update-models`: refresh the on-disk model catalog at
/// `~/.aj/models.json` from `models.dev`. The model selector
/// overlay reads that catalog at startup, so running this command
/// is how users surface freshly-released models to the picker
/// without restarting from a different catalog source.
///
/// The output is a one-line summary (added / removed /
/// price-changes counts plus total + destination path) suitable
/// for scripting.
pub async fn handle_update_models_command() -> Result<()> {
    let user_dir = aj_conf::Config::get_config_dir()?;
    let summary = aj_models::refresh::refresh_user_cache(&user_dir).await?;
    println!("{}", summary.one_line());
    Ok(())
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    /// A stored session and a legacy file with an archive sidecar.
    fn store_with_two_sessions() -> (TempDir, ProjectSessions, String, String) {
        use aj_agent::message::AgentMessage;
        use aj_models::types::{Message, UserMessage};
        use aj_session::{LogEntryKind, ThreadLog};

        let dir = TempDir::new().expect("tempdir");
        let persistence = ProjectSessions::new(dir.path().join("sessions"));
        let kept = {
            let mut log = ThreadLog::create(&persistence).expect("create log");
            // A log with nothing written is not stored, so it is not a
            // session the listing has.
            log.set_system_prompt("system".to_string())
                .expect("system prompt");
            log.append(
                AgentId::Main,
                LogEntryKind::Message {
                    message: AgentMessage::wire(Message::User(UserMessage::text("a prompt"))),
                },
            )
            .expect("a prompt");
            log.session_id().to_string()
        };
        let put_away = "2024-02-03-04-05-06-007".to_string();
        // Legacy sidecars only apply to unversioned streams.
        let second = persistence.sessions_dir().join(format!("{put_away}.jsonl"));
        let entries = persistence.read_entries(&kept).unwrap();
        let mut lines = Vec::new();
        for entry in entries {
            serde_json::to_writer(&mut lines, &entry).unwrap();
            lines.push(b'\n');
        }
        std::fs::write(second, lines).unwrap();
        let meta = persistence.sessions_dir().join("meta");
        std::fs::create_dir_all(&meta).expect("the sidecar directory");
        std::fs::write(meta.join(format!("{put_away}.archived")), "")
            .expect("archive the second session");
        (dir, persistence, kept, put_away)
    }

    #[test]
    fn the_listing_marks_the_sessions_the_store_says_are_archived() {
        let (_dir, persistence, kept, put_away) = store_with_two_sessions();
        let (_, Some(put_away)) = persistence.migrate_jsonl_with_id(&put_away).unwrap() else {
            panic!("expected fresh migration")
        };
        let lines = thread_listing(&persistence, true).unwrap();
        assert_eq!(lines.len(), 5);
        assert!(lines[0].ends_with(&kept));
        assert_eq!(lines[2], "");
        assert_eq!(
            lines[3],
            format!("2024-02-03 04:05:06  {put_away} [archived]")
        );
        for (row, session) in [(1, &kept), (4, &put_away)] {
            let thread = persistence.first_user_thread(session).unwrap().unwrap();
            assert_eq!(lines[row], format!("  {thread}"));
            assert_eq!(
                thread_listing(&persistence, false).unwrap()[row],
                format!("  {}", &thread.simple().to_string()[24..])
            );
        }
    }

    #[test]
    fn listing_ignores_legacy_files_and_sidecars() {
        let (_dir, persistence, _, put_away) = store_with_two_sessions();
        let meta = persistence.sessions_dir().join("meta");
        let saved = persistence.sessions_dir().join("saved-meta");
        std::fs::rename(&meta, &saved).unwrap();
        std::fs::write(&meta, "not a directory").unwrap();
        assert_eq!(thread_listing(&persistence, false).unwrap().len(), 2);
        assert!(persistence.get_latest_session_id().unwrap().is_some());

        std::fs::remove_file(&meta).unwrap();
        std::fs::rename(&saved, &meta).unwrap();
        let (_, Some(put_away)) = persistence.migrate_jsonl_with_id(&put_away).unwrap() else {
            panic!("expected fresh migration")
        };
        persistence.write_archived(&put_away, false).unwrap();
        std::fs::rename(&meta, &saved).unwrap();
        std::fs::write(&meta, "not a directory").unwrap();
        let lines = thread_listing(&persistence, false).unwrap();
        assert_eq!(lines.len(), 5);
        assert!(lines.iter().all(|line| !line.contains("[archived]")));
        assert!(persistence.get_latest_session_id().unwrap().is_some());
    }
}
