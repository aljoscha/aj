//! Session files that were never imported.
//!
//! Before the database, a session was a JSONL file in its project's
//! sessions directory, with its label and archive marker as sidecars
//! beside it (the layout of [`crate::jsonl::Directory`]). Such a file is
//! still a session until it is imported. It is listed by its id, with the
//! file's modification time and whether it is archived, and opening it
//! imports it. Only an import reads the file. From then on the database is
//! the session and the file is never read again. Nothing here writes a
//! session file or a sidecar.
//!
//! Everything that touches those files is in this module. The rest of the
//! crate deals with the database, and asks here only which sessions the
//! database does not hold yet, and to import one. Whether it holds one is
//! the caller's knowledge: no function here opens the database to find
//! out, except the imports, which write to it.
//!
//! Removing this module and its callers removes the support. JSONL as the
//! export and import format is [`crate::jsonl`] and stays.

use std::fs;
use std::path::{Path, PathBuf};

use crate::jsonl::{ARCHIVED_SIDECAR, Directory, TailRepair};
use crate::persistence::SessionMetadata;
use crate::sqlite::{SessionAnnotations, SqliteStore};
use crate::{ProjectSessions, SessionError, SessionLock};

fn directory(store: &ProjectSessions) -> Directory<'_> {
    Directory(store.sessions_dir())
}

/// Where the file of session `session_id` is, whether or not it exists.
pub(crate) fn session_path(store: &ProjectSessions, session_id: &str) -> PathBuf {
    directory(store).session_path(session_id)
}

/// Whether `sessions_dir` has a session file under `session_id`, which
/// makes the id taken.
pub(crate) fn takes_id(sessions_dir: &Path, session_id: &str) -> bool {
    Directory(sessions_dir).session_path(session_id).exists()
}

/// Whether the project has a session file under `session_id`.
pub(crate) fn holds(store: &ProjectSessions, session_id: &str) -> std::io::Result<bool> {
    session_path(store, session_id).try_exists()
}

/// Every session file of the project whose stem is a session id, as a
/// row with its modification time and nothing else. One directory read
/// and a `stat` per file. Contents are not opened. The caller leaves out
/// the sessions the database holds.
///
/// A stem the grammar rejects (see [`crate::id`]) is skipped: the store
/// refuses that id at every later lookup. A file that vanishes or turns
/// unreadable between the directory read and its `stat` is skipped too: a
/// listing must not break over one file.
pub(crate) fn sessions(store: &ProjectSessions) -> Result<Vec<SessionMetadata>, SessionError> {
    let mut sessions = Vec::new();
    for (session_id, metadata) in store.session_files(store.sessions_dir(), "jsonl")? {
        let Ok(modified) = metadata.modified() else {
            continue;
        };
        sessions.push(SessionMetadata::unimported(session_id, modified.into()));
    }
    Ok(sessions)
}

/// The row of one session file, `Ok(None)` when there is none. One
/// `stat`, no directory read. The caller has checked the id.
pub(crate) fn metadata(
    store: &ProjectSessions,
    session_id: &str,
) -> Result<Option<SessionMetadata>, SessionError> {
    let metadata = match fs::metadata(session_path(store, session_id)) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(SessionError::Io(err)),
    };
    if !metadata.is_file() {
        return Ok(None);
    }
    let modified = metadata.modified().map_err(SessionError::Io)?;
    Ok(Some(SessionMetadata::unimported(
        session_id.to_string(),
        modified.into(),
    )))
}

/// The session files that have an archive marker, which the import will
/// honour. One read of the sidecar directory and two `stat`s per marker.
/// No session file is opened. The caller leaves out the sessions the
/// database holds: a marker kept beside an imported session says nothing.
///
/// A marker that cannot be `stat`-ed fails the answer. A caller choosing
/// the latest session must not be handed one the user put away, and a
/// listing can show its rows without the markers.
pub(crate) fn archived(store: &ProjectSessions) -> Result<Vec<String>, SessionError> {
    let directory = directory(store);
    let mut archived = Vec::new();
    for (session_id, _) in store.sidecar_candidates(&directory.meta_dir(), ARCHIVED_SIDECAR)? {
        if directory.read_archived(&session_id)? && holds(store, &session_id)? {
            archived.push(session_id);
        }
    }
    Ok(archived)
}

/// The import [`crate::SessionLog::resume`] runs for a session the
/// database does not hold, under the caller's writer lock: the file's
/// entries with its label and archive marker, in one transaction. Returns
/// what the read did about an interrupted final entry.
///
/// A legacy file without entries has nothing to import: the session opens empty
/// and its first commit creates it. Its label and archive marker are
/// returned for that commit to store.
pub(crate) fn import_on_resume(
    store: &ProjectSessions,
    session_id: &str,
) -> Result<(Option<TailRepair>, Option<SessionAnnotations>), SessionError> {
    let source = directory(store).source(session_id, true)?;
    if source.is_empty_draft() {
        return Ok((source.tail_repair, Some(source.annotations)));
    }
    source.import(store, session_id)?;
    Ok((source.tail_repair, None))
}

impl ProjectSessions {
    /// Resolve an opening to its original Main thread without recovering any
    /// agent or settling a turn. The caller holds the session's writer lock.
    /// Legacy history is imported atomically. An empty legacy draft remains
    /// unstored and returns `None`; its sidecars remain available to its first
    /// durable action. This operation is not a read or a reservation.
    pub fn resolve_open(&self, session_id: &str) -> Result<Option<i64>, SessionError> {
        if !crate::is_valid_session_id(session_id) {
            return Err(crate::sqlite::SqliteError::InvalidSessionId(session_id.into()).into());
        }
        if !self.in_database(session_id)? {
            if !holds(self, session_id)? {
                return Err(SessionError::NotStored(session_id.into()));
            }
            let (_, draft) = import_on_resume(self, session_id)?;
            if draft.is_some() {
                return Ok(None);
            }
        }
        self.branches(session_id)?
            .into_iter()
            .map(|branch| branch.id)
            .min()
            .map(Some)
            .ok_or_else(|| SessionError::Corrupt("stored session has no Main thread".into()))
    }

    /// Import a session file under the ordinary session lock. Commit switches
    /// authority for entries and annotations together. The file and its
    /// sidecars remain untouched. A session file is never written after its
    /// import, so the database holding the session is the whole answer to
    /// "already imported".
    pub fn migrate_jsonl(&self, session_id: &str) -> Result<MigrationResult, SessionError> {
        let _lock = SessionLock::try_acquire(self, session_id, "migration")?
            .ok_or_else(|| SessionError::MigrationBusy(session_id.into()))?;
        if self.in_database(session_id)? {
            return Ok(MigrationResult::AlreadyImported);
        }
        directory(self)
            .source(session_id, true)?
            .nonempty()?
            .import(self, session_id)?;
        Ok(MigrationResult::Imported)
    }

    /// Validate a possible import without changing the store or creating locks.
    /// This is an advisory snapshot, not a reservation. Actual migration checks
    /// again under the writer lock. SQLite may need its normal WAL read sidecars.
    pub fn check_jsonl_migration(&self, session_id: &str) -> Result<MigrationResult, SessionError> {
        if SessionLock::is_held(self, session_id)? {
            return Err(SessionError::MigrationBusy(session_id.into()));
        }
        if self.in_database(session_id)? {
            return Ok(MigrationResult::AlreadyImported);
        }
        let source = directory(self).source(session_id, true)?.nonempty()?;
        // Run the actual import against a store in memory, not a weaker
        // parallel validator. No persistent database is created for this
        // check.
        source.import_into(&mut SqliteStore::in_memory(self.project_id())?, session_id)?;
        Ok(MigrationResult::WouldImport)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MigrationResult {
    Imported,
    AlreadyImported,
    WouldImport,
}

impl std::fmt::Display for MigrationResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Imported => "imported into SQLite",
            Self::AlreadyImported => "already imported into SQLite",
            Self::WouldImport => "would import into SQLite",
        })
    }
}

#[derive(Debug)]
pub struct MigrationReport {
    pub project_id: String,
    /// Absent when a project directory could not be enumerated.
    pub session_id: Option<String>,
    pub result: Result<MigrationResult, SessionError>,
}

/// Import every session file under `root` and its project directories.
/// Reports each outcome as it completes and continues past individual failures.
/// SQLite files found there are not opened. The root itself covers projects
/// whose bucket name was empty, using the existing directory identity.
pub fn migrate_all_jsonl(
    database: &Path,
    root: &Path,
    dry_run: bool,
    mut report: impl FnMut(MigrationReport),
) -> Result<(), SessionError> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let mut projects = vec![root.to_path_buf()];
    for entry in entries {
        let entry = entry?;
        if entry.path().is_dir() {
            projects.push(entry.path());
        }
    }
    projects.sort();
    for directory in projects {
        let project = directory
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let result = (|| {
            if directory
                .file_name()
                .and_then(|name| name.to_str())
                .is_none()
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "project name is not UTF-8",
                )
                .into());
            }
            let store = ProjectSessions::for_project(
                database.to_path_buf(),
                directory.clone(),
                project.clone(),
            );
            let mut sources = fs::read_dir(&directory)?.collect::<Result<Vec<_>, _>>()?;
            sources.sort_by_key(|entry| entry.file_name());
            for source in sources {
                let path = source.path();
                if path.extension().and_then(|extension| extension.to_str()) != Some("jsonl") {
                    continue;
                }
                let id = path
                    .file_stem()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned();
                let result = (|| {
                    if path.file_stem().and_then(|name| name.to_str()).is_none() {
                        return Err(SessionError::InvalidSessionId(id.clone()));
                    }
                    if !source.metadata()?.is_file() {
                        return Ok(None);
                    }
                    let result = if dry_run {
                        store.check_jsonl_migration(&id)
                    } else {
                        store.migrate_jsonl(&id)
                    }?;
                    Ok(Some(result))
                })();
                match result {
                    Ok(None) => continue,
                    Ok(Some(result)) => report(MigrationReport {
                        project_id: project.clone(),
                        session_id: Some(id),
                        result: Ok(result),
                    }),
                    Err(error) => report(MigrationReport {
                        project_id: project.clone(),
                        session_id: Some(id),
                        result: Err(error),
                    }),
                }
            }
            Ok::<(), SessionError>(())
        })();
        if let Err(error) = result {
            report(MigrationReport {
                project_id: project,
                session_id: None,
                result: Err(error),
            });
        }
    }
    Ok(())
}
