//! Explicit migration of pre-database JSONL files and their sidecars.
//! Normal session lookups never consult this directory.

use crate::jsonl::Directory;
use crate::sqlite::SqliteStore;
use crate::{ProjectSessions, SessionError, SessionLock};
use std::fs;
use std::path::Path;

#[cfg(any(test, feature = "test-support"))]
pub(crate) fn session_path(store: &ProjectSessions, id: &str) -> std::path::PathBuf {
    Directory(store.sessions_dir()).session_path(id)
}

impl ProjectSessions {
    fn already_migrated(&self, id: &str) -> Result<bool, SessionError> {
        Ok(SqliteStore::migration_seen(
            &self.sqlite_path(),
            self.project_id(),
            id,
        )?)
    }

    /// The history and its migration record commit together. Only the record
    /// survives deletion. A retry never needs to open a migrated file.
    pub fn migrate_jsonl(&self, session_id: &str) -> Result<MigrationResult, SessionError> {
        self.migrate_jsonl_with_id(session_id)
            .map(|(result, _)| result)
    }

    /// Return the new session's UUID on a fresh import. A migration record
    /// identifies a processed file, not a way to find the session afterward.
    pub fn migrate_jsonl_with_id(
        &self,
        session_id: &str,
    ) -> Result<(MigrationResult, Option<String>), SessionError> {
        let _lock = SessionLock::try_acquire(self, session_id, "migration")?
            .ok_or_else(|| SessionError::MigrationBusy(session_id.into()))?;
        if self.already_migrated(session_id)? {
            return Ok((MigrationResult::AlreadyImported, None));
        }
        let imported = Directory(self.sessions_dir())
            .source(session_id, true)?
            .nonempty()?
            .import_into(&mut self.sqlite_writer()?, session_id, Some(session_id))?;
        Ok((MigrationResult::Imported, Some(imported)))
    }

    /// Validate a possible import without changing the store or creating locks.
    /// This is an advisory snapshot, not a reservation. Actual migration checks
    /// again under the writer lock. SQLite may need its normal WAL read sidecars.
    pub fn check_jsonl_migration(&self, session_id: &str) -> Result<MigrationResult, SessionError> {
        if SessionLock::is_held(self, session_id)? {
            return Err(SessionError::MigrationBusy(session_id.into()));
        }
        if self.already_migrated(session_id)? {
            return Ok(MigrationResult::AlreadyImported);
        }
        let source = Directory(self.sessions_dir())
            .source(session_id, true)?
            .nonempty()?;
        // Run the actual import against a store in memory, not a weaker
        // parallel validator. No persistent database is created for this
        // check.
        source.import_into(
            &mut SqliteStore::in_memory(self.project_id())?,
            session_id,
            Some(session_id),
        )?;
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
    /// The UUID of a newly imported session, never the source filename.
    pub imported_id: Option<String>,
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
                        store
                            .check_jsonl_migration(&id)
                            .map(|result| (result, None))
                    } else {
                        store.migrate_jsonl_with_id(&id)
                    }?;
                    Ok(Some(result))
                })();
                match result {
                    Ok(None) => continue,
                    Ok(Some((result, imported_id))) => report(MigrationReport {
                        project_id: project.clone(),
                        session_id: Some(id),
                        imported_id,
                        result: Ok(result),
                    }),
                    Err(error) => report(MigrationReport {
                        project_id: project.clone(),
                        session_id: Some(id),
                        imported_id: None,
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
                imported_id: None,
                result: Err(error),
            });
        }
    }
    Ok(())
}
