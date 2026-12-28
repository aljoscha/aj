//! Project-level session discovery.
//!
//! [`ProjectSessions`] is the owner of a project's sessions. It
//! lists them (for `aj list-sessions` and `aj continue`), answers for one
//! session without opening it, and hands [`crate::log::SessionLog`]
//! its connection to the database.
//!
//! The sessions are the ones in the database, plus the session files that
//! were never imported. Such a file is listed with its id, its modification
//! time and whether it is archived, and nothing else is known of it until
//! it is opened, which imports it (see [`crate::legacy`]). Everything else
//! here answers for stored sessions only. No file of a session is read
//! here.

use aj_models::types::{Message, UserContent};
use chrono::{DateTime, NaiveDateTime, Utc};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use crate::legacy;
use crate::log::{LogEntry, LogEntryKind, SessionError, ThreadKind};

pub use crate::legacy::MigrationResult;

/// One project's sessions: where its database is, the project it is scoped
/// to, and the directory that holds its writer locks and any session file
/// that was never imported.
#[derive(Clone)]
pub struct ProjectSessions {
    sessions_dir: PathBuf,
    database_path: PathBuf,
    project_id: String,
}

impl ProjectSessions {
    /// Open an isolated store rooted at `sessions_dir`, with project `default`.
    /// Hosts sharing the global database use [`Self::for_project`] instead.
    pub fn new(sessions_dir: PathBuf) -> Self {
        Self::for_project(
            sessions_dir.join("sessions.sqlite3"),
            sessions_dir,
            "default".into(),
        )
    }

    /// Scope a shared database to one project. `sessions_dir` retains that
    /// project's legacy JSONL files and writer locks. Construction performs no
    /// I/O and never imports an intermediate SQLite database from that directory.
    pub fn for_project(database_path: PathBuf, sessions_dir: PathBuf, project_id: String) -> Self {
        Self {
            sessions_dir,
            database_path,
            project_id,
        }
    }

    pub fn project_id(&self) -> &str {
        &self.project_id
    }

    /// Explicitly discover sibling projects in this database and legacy root.
    /// Missing legacy directories do not hide database-only projects. This
    /// never opens SQLite files found inside individual project directories.
    pub fn projects(&self) -> Result<Vec<Self>, SessionError> {
        let root = self.sessions_dir.parent().unwrap_or(&self.sessions_dir);
        let mut projects = BTreeMap::from([(self.project_id.clone(), self.clone())]);
        let directories = match fs::read_dir(root) {
            Ok(entries) => Some(entries),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        for entry in directories.into_iter().flatten() {
            let entry = entry?;
            if !entry.path().is_dir() || entry.path() == self.sessions_dir {
                continue;
            }
            let name = entry.file_name().into_string().map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "project directory name is not UTF-8",
                )
            })?;
            projects.insert(
                name.clone(),
                Self::for_project(self.database_path.clone(), entry.path(), name),
            );
        }
        if let Some(store) = self.sqlite_reader()? {
            for project in store.project_ids()? {
                // Catalog identities become legacy paths here, not at SQL query
                // sites. Refuse names that could escape the legacy store root.
                if Path::new(&project)
                    .file_name()
                    .and_then(|name| name.to_str())
                    != Some(project.as_str())
                {
                    return Err(SessionError::Corrupt(
                        "project identity is not a directory name".into(),
                    ));
                }
                projects.entry(project.clone()).or_insert_with(|| {
                    Self::for_project(self.database_path.clone(), root.join(&project), project)
                });
            }
        }
        Ok(projects.into_values().collect())
    }

    pub fn sqlite_path(&self) -> PathBuf {
        self.database_path.clone()
    }

    /// Where the background tasks this database records write their
    /// output and exit files: `tasks` beside the database, `~/.aj/tasks`
    /// for the user's own. The files belong to the database that names
    /// them, so a store somewhere else never reads or deletes these.
    /// Resolving it creates nothing.
    ///
    /// A background task can outlive the process that started it, and a
    /// later process finds it by these files, so they are kept out of the
    /// temp directory, which the system cleans.
    pub fn tasks_dir(&self) -> PathBuf {
        let beside = self
            .database_path
            .parent()
            .unwrap_or_else(|| Path::new("."));
        beside.join("tasks")
    }

    pub(crate) fn sqlite_writer(&self) -> Result<crate::sqlite::SqliteStore, SessionError> {
        Ok(crate::sqlite::SqliteStore::open_project(
            &self.database_path,
            &self.project_id,
        )?)
    }

    /// A connection to an existing database for queries, `None` when there
    /// is no database. An unreadable database is an error, never permission
    /// to fall back to a stale JSONL source.
    pub(crate) fn sqlite_reader(&self) -> Result<Option<Reader>, SessionError> {
        Reader::checkout(&self.database_path, &self.project_id)
    }

    /// Every entry of a stored session in append order. Takes no writer
    /// lock, so a live session reads one committed snapshot.
    pub fn read_entries(&self, session_id: &str) -> Result<Vec<crate::LogEntry>, SessionError> {
        if self.in_database(session_id)?
            && let Some(store) = self.sqlite_reader()?
        {
            return Ok(store.full_entries(session_id)?);
        }
        Err(SessionError::NotStored(session_id.to_string()))
    }

    /// Make every later label and archive write to this database fail, as a
    /// full disk would, while reads keep working.
    #[cfg(any(test, feature = "test-support"))]
    pub fn refuse_sqlite_annotation_writes(&self) {
        self.sqlite_writer()
            .expect("open the session database")
            .refuse_annotation_writes();
    }

    /// Lift [`Self::refuse_sqlite_annotation_writes`].
    #[cfg(any(test, feature = "test-support"))]
    pub fn allow_sqlite_annotation_writes(&self) {
        self.sqlite_writer()
            .expect("open the session database")
            .allow_annotation_writes();
    }

    /// Make every later save of pending work to this database fail, as a
    /// full disk would, while reads keep working.
    #[cfg(any(test, feature = "test-support"))]
    pub fn refuse_sqlite_pending_writes(&self) {
        self.sqlite_writer()
            .expect("open the session database")
            .refuse_pending_writes();
    }

    /// Lift [`Self::refuse_sqlite_pending_writes`].
    #[cfg(any(test, feature = "test-support"))]
    pub fn allow_sqlite_pending_writes(&self) {
        self.sqlite_writer()
            .expect("open the session database")
            .allow_pending_writes();
    }

    /// Make every later append of an entry to this database fail, or
    /// none, while reads and other writes keep working.
    #[cfg(any(test, feature = "test-support"))]
    pub fn refuse_sqlite_entry_writes(&self, refuse: bool) {
        self.sqlite_writer()
            .expect("open the session database")
            .refuse_every_entry_write(refuse);
    }

    /// Make every later write that stores a turn as ended in this database
    /// fail, or none, while reads and other writes keep working.
    #[cfg(any(test, feature = "test-support"))]
    pub fn refuse_sqlite_turn_end_writes(&self, refuse: bool) {
        self.sqlite_writer()
            .expect("open the session database")
            .refuse_turn_end_writes(refuse);
    }

    /// Refuse task-id allocation without refusing session entries or turns.
    #[cfg(any(test, feature = "test-support"))]
    pub fn refuse_sqlite_task_allocations(&self, refuse: bool) {
        self.sqlite_writer()
            .expect("open the session database")
            .refuse_task_allocations(refuse);
    }

    /// Make every later insert or delete of a task record in this database
    /// fail, or neither, while reads keep working.
    #[cfg(any(test, feature = "test-support"))]
    pub fn refuse_sqlite_task_writes(&self, insert: bool, delete: bool) {
        self.sqlite_writer()
            .expect("open the session database")
            .refuse_task_writes(insert, delete);
    }

    /// The id and pid of every task the database records for the session,
    /// whichever thread it belongs to, in id order.
    #[cfg(any(test, feature = "test-support"))]
    pub fn recorded_tasks(&self, session_id: &str) -> Vec<(usize, u32)> {
        self.sqlite_writer()
            .expect("open the session database")
            .all_tasks(session_id)
            .expect("read the task records")
    }

    /// Everything the database stores for the session beside its entries:
    /// its threads with their turns, its pending inputs and its
    /// recorded tasks, one line each.
    #[cfg(any(test, feature = "test-support"))]
    pub fn stored_rows(&self, session_id: &str) -> Vec<String> {
        self.sqlite_writer()
            .expect("open the session database")
            .rows(session_id)
            .expect("read the session's rows")
    }

    /// How many committed transactions the database's write-ahead log
    /// holds. Every write of a session commits one, so the difference
    /// between two readings is how many writes were made in between,
    /// provided no checkpoint restarted the log: one runs when the last
    /// connection closes or the log has grown by a thousand pages.
    #[cfg(any(test, feature = "test-support"))]
    pub fn committed_writes(&self) -> u64 {
        let mut path = self.sqlite_path().into_os_string();
        path.push("-wal");
        let Ok(wal) = std::fs::read(path) else {
            return 0;
        };
        let word = |at: usize| wal.get(at..at + 4).map(|bytes| bytes.try_into().unwrap());
        let Some(page) = word(8).map(u32::from_be_bytes) else {
            return 0;
        };
        let salts = (word(16), word(20));
        let frame = 24 + usize::try_from(page).unwrap();
        let mut commits = 0;
        // A frame of the current log carries the header's salts. A commit
        // frame records the database's size, which is not zero.
        for at in (32..wal.len()).step_by(frame) {
            if (word(at + 8), word(at + 12)) != salts || at + frame > wal.len() {
                break;
            }
            commits += u64::from(word(at + 4) != Some([0; 4]));
        }
        commits
    }

    /// Damage sub-agent `agent`'s stored runs in the session: no entry of
    /// them can be read any more, and their turns are stored as working.
    #[cfg(any(test, feature = "test-support"))]
    pub fn damage_sub_agent(&self, session_id: &str, agent: usize) {
        self.sqlite_writer()
            .expect("open the session database")
            .damage_sub_agent(session_id, agent)
            .expect("damage the sub-agent's runs");
    }

    /// The pid of every command the database records for this project, so a
    /// test can stop what it started. Empty when there is no database.
    #[cfg(any(test, feature = "test-support"))]
    pub fn recorded_task_pids(&self) -> Vec<u32> {
        if !self.database_path.exists() {
            return Vec::new();
        }
        self.sqlite_writer()
            .and_then(|store| Ok(store.all_task_pids()?))
            .unwrap_or_default()
    }

    /// Whether the database holds the session. One that it does not hold
    /// may still exist as a JSONL file that has not been imported.
    pub fn in_database(&self, session_id: &str) -> Result<bool, SessionError> {
        if !crate::is_valid_session_id(session_id) {
            return Err(SessionError::InvalidSessionId(session_id.into()));
        }
        match self.sqlite_reader()? {
            Some(store) => Ok(store.contains_session(session_id)?),
            None => Ok(false),
        }
    }

    /// Storage problems in this store's database, one line each. `None` when
    /// no database exists yet. Read-only, and repairs nothing.
    pub fn check_database(&self) -> Result<Option<Vec<String>>, SessionError> {
        if !self.sqlite_path().exists() {
            return Ok(None);
        }
        Ok(Some(crate::sqlite::check_database(&self.sqlite_path())?))
    }

    /// Every command the database records as running, in every project and
    /// session, each with its project and session id. Empty when no
    /// database exists yet. Read-only: whether a command's process is
    /// still alive is the caller's to find out.
    pub fn task_records(&self) -> Result<Vec<(String, String, crate::TaskRecord)>, SessionError> {
        if !self.sqlite_path().exists() {
            return Ok(Vec::new());
        }
        Ok(crate::sqlite::task_records(&self.sqlite_path())?)
    }

    pub fn sessions_dir(&self) -> &std::path::Path {
        &self.sessions_dir
    }

    /// Original Main's tag, used as the session display tag, `Ok(None)` when it has none or the
    /// database does not hold the session.
    ///
    /// Callers listing a whole store use [`Self::listing`].
    pub fn read_tag(&self, session_id: &str) -> Result<Option<String>, SessionError> {
        Ok(self.annotations(session_id)?.tag)
    }

    /// Whether a stored session is archived. `Ok(false)` when the database
    /// does not hold the session.
    ///
    /// Callers listing a whole store use [`Self::listing`]
    /// instead.
    pub fn read_archived(&self, session_id: &str) -> Result<bool, SessionError> {
        Ok(self.annotations(session_id)?.archived)
    }

    fn annotations(
        &self,
        session_id: &str,
    ) -> Result<crate::sqlite::SessionAnnotations, SessionError> {
        if !crate::is_valid_session_id(session_id) {
            return Ok(Default::default());
        }
        match self.sqlite_reader()? {
            Some(store) => Ok(store.annotations(session_id)?),
            None => Ok(Default::default()),
        }
    }

    /// Set or clear original Main's tag (the session display tag). Callers hold the session's
    /// lock, which is what orders two writers.
    ///
    /// A session the database does not hold is refused with
    /// [`SessionError::NotStored`]. A JSONL session is imported when it is
    /// opened, and its file and sidecars are never written. A session
    /// that is not stored yet keeps its label with its log (see
    /// [`crate::SessionLog::set_tag`]).
    ///
    /// `tag` is expected to have been through [`crate::tag::normalize_tag`]
    /// already, so this writes what it is given.
    ///
    /// An id the grammar rejects is an error rather than a quiet no-op. A
    /// caller that took the `Ok` for a write would go on to publish a label
    /// the store does not hold: the tag command sets the session's row on
    /// the strength of this returning.
    pub fn write_tag(&self, session_id: &str, tag: Option<&str>) -> Result<(), SessionError> {
        if !self.in_database(session_id)? {
            return Err(SessionError::NotStored(session_id.to_string()));
        }
        Ok(self.sqlite_writer()?.set_tag(session_id, tag)?)
    }

    /// Set or clear the archived bit of a stored session. A session the
    /// database does not hold is refused, as [`Self::write_tag`] refuses
    /// it. Callers hold the session's lock.
    pub fn write_archived(&self, session_id: &str, archived: bool) -> Result<(), SessionError> {
        if !self.in_database(session_id)? {
            return Err(SessionError::NotStored(session_id.to_string()));
        }
        Ok(self.sqlite_writer()?.set_archived(session_id, archived)?)
    }

    /// Every per-session file under `dir` carrying `extension`, with the stat
    /// it was found at.
    ///
    /// The sweep shape every per-session axis shares: one directory read plus
    /// one `stat` per file found, never a `stat` per session in the store. A
    /// directory that does not exist reads empty, which is what makes an axis
    /// no session has used cost a single failed `read_dir`.
    ///
    /// Display semantics: a file whose stat fails for any reason is dropped,
    /// because a listing that loses one row is still worth rendering. A caller
    /// whose control flow turns on the answer starts from
    /// [`Self::sidecar_candidates`] and judges each `stat` itself.
    pub(crate) fn session_files(
        &self,
        dir: &Path,
        extension: &str,
    ) -> Result<Vec<(String, fs::Metadata)>, SessionError> {
        let mut found = Vec::new();
        for (session_id, path) in self.sidecar_candidates(dir, extension)? {
            let Ok(metadata) = fs::metadata(&path) else {
                // Vanished since the directory read, or unreadable; either
                // way this axis would rather lose the row than the listing.
                continue;
            };
            // A directory named like one of these files is not one, and
            // offering it would cost a failed open at every enumeration for
            // the life of the store: the read fails, so nothing is cached, so
            // it is tried again next time.
            if !metadata.is_file() {
                continue;
            }
            found.push((session_id, metadata));
        }
        Ok(found)
    }

    /// Every path under `dir` that is named like a per-session `extension`
    /// sidecar, with the session id its stem carries.
    ///
    /// One directory read and no `stat`: this is only the question of what a
    /// name claims to be, which is the half both the display sweep and the
    /// strict sweep agree on. What a caller does about a file that will not
    /// stat is the half they differ on, so it is left to them.
    pub(crate) fn sidecar_candidates(
        &self,
        dir: &Path,
        extension: &str,
    ) -> Result<Vec<(String, PathBuf)>, SessionError> {
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(err.into()),
        };
        let mut found = Vec::new();
        for entry in entries {
            let path = entry?.path();
            if path.extension().and_then(|s| s.to_str()) != Some(extension) {
                continue;
            }
            let Some(session_id) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if !crate::id::is_valid_session_id(session_id) {
                continue;
            }
            found.push((session_id.to_string(), path));
        }
        Ok(found)
    }

    /// Every session of the project, latest first. A stored session comes
    /// with the facts that fingerprint it. A session file that was never
    /// imported comes with its modification time only (see
    /// [`SessionMetadata::last_seq`]). No entry of a session is read.
    pub fn list_sessions(&self) -> Result<Vec<SessionMetadata>, SessionError> {
        let (mut sessions, stored) = self.files_and_stored()?;
        sessions.extend(stored.into_iter().map(|session| session.metadata));
        sessions.sort_by(|left, right| newest_session_first(&left.session_id, &right.session_id));
        Ok(sessions)
    }

    /// Every session of the project with its label and archived bit, in no
    /// particular order. No entry of a session is read.
    ///
    /// The stored sessions come from one query, so no row mixes two states
    /// of its session and the rows together are one state of the database.
    /// A session file that was never imported has no label, and is archived
    /// when a marker beside it says so.
    ///
    /// A store that cannot be read is an error, the markers included: a
    /// caller keeps what it knew rather than taking a part for the whole.
    pub fn listing(&self) -> Result<Vec<SessionListing>, SessionError> {
        let (files, mut sessions) = self.files_and_stored()?;
        // The markers say something about unimported files only, so a
        // project without any does not read their directory.
        let marked: HashSet<String> = if files.is_empty() {
            HashSet::new()
        } else {
            legacy::archived(self)?.into_iter().collect()
        };
        sessions.extend(files.into_iter().map(|metadata| SessionListing {
            archived: marked.contains(&metadata.session_id),
            tag: None,
            metadata,
        }));
        Ok(sessions)
    }

    /// The session files the database does not hold, and the sessions it
    /// holds.
    ///
    /// The files are listed before the database is read. An import that
    /// commits in between is then a stored session whose file is left out.
    /// The other order would list it as a file that was never imported.
    fn files_and_stored(
        &self,
    ) -> Result<(Vec<SessionMetadata>, Vec<SessionListing>), SessionError> {
        let mut files = legacy::sessions(self)?;
        let Some(store) = self.sqlite_reader()? else {
            return Ok((files, Vec::new()));
        };
        let stored: Vec<SessionListing> = store
            .list_sessions()?
            .into_iter()
            .map(|(m, annotations)| SessionListing {
                metadata: SessionMetadata::new(m.id, m.updated_at, m.last_seq),
                tag: annotations.tag,
                archived: annotations.archived,
            })
            .collect();
        let imported: HashSet<&str> = stored
            .iter()
            .map(|session| session.metadata.session_id.as_str())
            .collect();
        files.retain(|m| !imported.contains(m.session_id.as_str()));
        Ok((files, stored))
    }

    /// The row [`Self::list_sessions`] has for one session, `Ok(None)` when
    /// the store holds no session under that id.
    ///
    /// The single-id form of [`Self::list_sessions`], for the membership
    /// question a lookup asks. It costs one query, and one `stat` when the
    /// database does not hold the session, which is what keeps "is this id
    /// one of mine" off the size of the store.
    ///
    /// An id the grammar rejects answers `Ok(None)` without touching the
    /// filesystem: it cannot name a session in this store, and turning it
    /// into a path is exactly what must not happen (see [`crate::id`]).
    ///
    /// Absence and failure are separate answers. A store this process cannot
    /// read is not a store without the session in it, and a caller that
    /// conflated the two would report a session it holds a directory row for
    /// as gone.
    pub fn session_metadata(
        &self,
        session_id: &str,
    ) -> Result<Option<SessionMetadata>, SessionError> {
        if !crate::id::is_valid_session_id(session_id) {
            return Ok(None);
        }
        if let Some(store) = self.sqlite_reader()?
            && let Some(m) = store.session_metadata(session_id)?
        {
            return Ok(Some(SessionMetadata::new(m.id, m.updated_at, m.last_seq)));
        }
        legacy::metadata(self, session_id)
    }

    /// Get the latest session ID, if any exist.
    ///
    /// Archived sessions are passed over. Archiving puts a session away
    /// without closing it, so an explicit id still resumes one; this is the
    /// branch that picks a session nobody named, which is where "put away"
    /// has to mean something. Same rule as bare `aj connect`, which filters
    /// the peer's rows for the same reason. The filter belongs here rather
    /// than in [`Self::list_sessions`], because every listing depends on the
    /// unfiltered read.
    ///
    /// An unreadable listing is an error, not permission to select a
    /// session whose archive state is unknown.
    pub fn get_latest_session_id(&self) -> Result<Option<String>, SessionError> {
        Ok(self
            .listing()?
            .into_iter()
            .filter(|session| !session.archived)
            .map(|session| session.metadata.session_id)
            .max())
    }

    /// The preview of a stored session, read without loading or locking it.
    /// `Ok(None)` when the database does not hold the session: a session
    /// file that was never imported has no preview until it is opened. A
    /// sticky `cancel` drops an interrupted read, which is `Ok(None)` too,
    /// rather than returning partial counts.
    pub fn session_preview(
        &self,
        session_id: &str,
        cancel: &dyn Fn() -> bool,
    ) -> Result<Option<SessionPreview>, SessionError> {
        if !crate::is_valid_session_id(session_id) {
            return Err(SessionError::InvalidSessionId(session_id.to_string()));
        }
        if cancel() {
            return Ok(None);
        }
        let Some(store) = self.sqlite_reader()? else {
            return Ok(None);
        };
        let Some(metadata) = store.session_metadata(session_id)? else {
            return Ok(None);
        };
        let mut preview = {
            // Counts and times come from the index. Only the entries that
            // can supply the preview text are read, and only until one does.
            let summary = store.message_summary(session_id)?;
            let mut accumulator = PreviewAccumulator {
                message_count: summary.count,
                last_message_at: summary.last_at,
                ..Default::default()
            };
            store.scan(session_id, "user", true, |entry| {
                accumulator.push_text(&entry);
                accumulator.first_user_message.is_none() && !cancel()
            })?;
            if accumulator.first_user_message.is_none() {
                store.scan(session_id, "goal_change", false, |entry| {
                    accumulator.push_text(&entry);
                    accumulator.first_goal_objective.is_none() && !cancel()
                })?;
            }
            accumulator.finish(session_id, metadata.updated_at)
        };
        if cancel() {
            return Ok(None);
        }
        // The label and the archived bit are display metadata here: one that
        // cannot be read leaves the preview unlabelled or unarchived rather
        // than failing it.
        preview.tag = self.read_tag(session_id).ok().flatten();
        preview.archived = self.read_archived(session_id).unwrap_or(false);
        Ok(Some(preview))
    }
}

/// One session as a listing shows it: its row, its label and whether the
/// user put it away.
#[derive(Clone, Debug)]
pub struct SessionListing {
    pub metadata: SessionMetadata,
    /// `None` when the session has no label, and for a session file that
    /// was never imported.
    pub tag: Option<String>,
    pub archived: bool,
}

/// Read connections no reader is using, kept for the next one.
static IDLE_READERS: std::sync::Mutex<Vec<IdleReader>> = std::sync::Mutex::new(Vec::new());

/// How many idle read connections the process keeps. Readers beyond that
/// open a connection and close it.
const MAX_IDLE_READERS: usize = 4;

struct IdleReader {
    store: crate::sqlite::SqliteStore,
    database: PathBuf,
    project: String,
    /// Device and inode of the file the connection was opened on.
    file: (u64, u64),
}

/// A read-only connection to one project's sessions, borrowed from the
/// process's idle connections and returned to them when dropped.
///
/// A connection is reused only for the database file it was opened on. One
/// whose file was replaced or removed is closed, so a reader never answers
/// from a database that is no longer at its path.
pub(crate) struct Reader(Option<IdleReader>);

impl Reader {
    pub(crate) fn checkout(
        database: &std::path::Path,
        project: &str,
    ) -> Result<Option<Self>, SessionError> {
        use std::os::unix::fs::MetadataExt;
        let file = match fs::metadata(database) {
            Ok(metadata) => Some((metadata.dev(), metadata.ino())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        let idle = {
            let mut idle = IDLE_READERS.lock().expect("idle readers mutex poisoned");
            // Connections to a file that is no longer at the path are
            // closed here.
            idle.retain(|reader| reader.database != database || Some(reader.file) == file);
            let found = idle
                .iter()
                .position(|reader| reader.database == database && reader.project == project);
            found.map(|index| idle.swap_remove(index))
        };
        let Some(file) = file else {
            return Ok(None);
        };
        if idle.is_some() {
            return Ok(Some(Self(idle)));
        }
        let store = crate::sqlite::SqliteStore::open_project_read_only(database, project)?;
        Ok(Some(Self(Some(IdleReader {
            store,
            database: database.to_owned(),
            project: project.to_owned(),
            file,
        }))))
    }
}

impl std::ops::Deref for Reader {
    type Target = crate::sqlite::SqliteStore;

    fn deref(&self) -> &Self::Target {
        &self.0.as_ref().expect("held until drop").store
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        let Some(mut reader) = self.0.take() else {
            return;
        };
        // Reuse only the SQLite connection. Another host may have appended
        // since this snapshot and the next reader starts a fresh epoch.
        reader.store.timeline = Default::default();
        let mut idle = IDLE_READERS.lock().expect("idle readers mutex poisoned");
        if idle.len() < MAX_IDLE_READERS {
            idle.push(reader);
        }
    }
}

/// One row of a session listing.
#[derive(Debug, Clone)]
pub struct SessionMetadata {
    pub session_id: String,
    /// When a stored session last changed. For a session file that was
    /// never imported, the file's modification time.
    pub modified_at: DateTime<Utc>,
    /// Aggregate of the surviving Main clocks, not a cursor. Paired with
    /// `modified_at` this fingerprints the session for callers caching
    /// values derived from it.
    ///
    /// `None` for a session file that was never imported. Its id and
    /// `modified_at` are all that is known of it: it has no preview, size
    /// or label, and its prompts are in no history, until it is opened.
    pub last_seq: Option<u64>,
}

impl SessionMetadata {
    /// The row of a stored session.
    pub fn new(session_id: String, modified_at: DateTime<Utc>, last_seq: u64) -> Self {
        Self {
            session_id,
            modified_at,
            last_seq: Some(last_seq),
        }
    }

    /// The row of a session file that was never imported.
    pub(crate) fn unimported(session_id: String, modified_at: DateTime<Utc>) -> Self {
        Self {
            session_id,
            modified_at,
            last_seq: None,
        }
    }

    /// Whether the database holds the session. A session that it does not
    /// hold is imported when it is opened.
    pub fn is_stored(&self) -> bool {
        self.last_seq.is_some()
    }

    /// The modification time, formatted for the `list-sessions` output.
    ///
    /// Derived on demand rather than held: a listing that only fingerprints
    /// files (the session host's directory refresh) enumerates the whole store
    /// on a timer and never renders a row.
    pub fn modified_display(&self) -> String {
        self.modified_at.format("%Y-%m-%d %H:%M:%S UTC").to_string()
    }
}

/// Richer per-session snapshot used by the interactive session
/// selector overlay.
///
/// Unlike [`SessionMetadata`], a [`SessionPreview`] counts the session's
/// `Message` entries and carries the first nonempty user-role text block,
/// falling back to the first nonempty goal objective. The counts come from
/// the index and only the entries that can supply the text are read. Only a
/// stored session has one.
#[derive(Debug, Clone)]
pub struct SessionPreview {
    /// The session id (e.g. `2025-05-11-14-22-03-512`).
    pub session_id: String,
    /// When the session last changed. Held as a real [`DateTime`] (not a
    /// pre-formatted string) so the renderer can choose whatever date/age
    /// formatting it likes.
    pub modified: DateTime<Utc>,
    /// Session creation time. Parsed from `session_id` (which is
    /// minted as a millisecond-precision UTC timestamp on
    /// [`crate::log::SessionLog::create`]). Falls back to
    /// `modified` when the id doesn't parse, so an id this build doesn't
    /// recognise still produces a structurally complete row.
    pub created_at: DateTime<Utc>,
    /// Time of the most recent message-kind entry: the
    /// [`LogEntry::timestamp`] of the last [`LogEntryKind::Message`] entry
    /// appended. Falls back to `modified` when that entry carries no
    /// timestamp or no message-kind entry has been appended yet.
    pub last_message_at: DateTime<Utc>,
    /// Number of [`LogEntryKind::Message`] entries in the
    /// log. User, assistant, and tool_result messages all
    /// contribute; non-message entries (`SystemPrompt`) are
    /// skipped.
    pub message_count: usize,
    /// Display text from the first nonempty main-thread, user-role textual block,
    /// falling back to the first nonempty `GoalChange` objective.
    /// Internal context and delegated task prompts are not user input. Later goal
    /// edits or clears do not replace the fallback. `None` when neither source
    /// has nonempty text.
    /// Text is trimmed but not truncated. This display fallback does not
    /// contribute to `message_count` or `last_message_at`.
    pub first_user_message: Option<String>,
    /// The label the session carries, `None` when it has none.
    ///
    /// It is not an entry of the session, so
    /// [`ProjectSessions::session_preview`] fills it in after the
    /// entries are read.
    pub tag: Option<String>,
    /// Whether the session is archived.
    ///
    /// Filled in like `tag`.
    pub archived: bool,
}

#[derive(Default)]
struct PreviewAccumulator {
    message_count: usize,
    first_user_message: Option<String>,
    first_goal_objective: Option<String>,
    last_message_at: Option<DateTime<Utc>>,
}

impl PreviewAccumulator {
    /// Take the preview text this entry offers, if none is held yet.
    fn push_text(&mut self, entry: &LogEntry) {
        if let LogEntryKind::Message { message } = &entry.entry {
            if self.first_user_message.is_none()
                && entry.thread == ThreadKind::Main
                && let Some(Message::User(user)) = message.as_stored_wire()
            {
                self.first_user_message = first_user_text(&user.content);
            }
        } else if self.first_goal_objective.is_none()
            && let LogEntryKind::GoalChange { goal: Some(goal) } = &entry.entry
            && !goal.objective.trim().is_empty()
        {
            self.first_goal_objective = Some(goal.objective.trim().to_owned());
        }
    }

    fn finish(self, session_id: &str, modified: DateTime<Utc>) -> SessionPreview {
        SessionPreview {
            session_id: session_id.to_owned(),
            modified,
            created_at: parse_session_id_created_at(session_id).unwrap_or(modified),
            last_message_at: self.last_message_at.unwrap_or(modified),
            message_count: self.message_count,
            first_user_message: self.first_user_message.or(self.first_goal_objective),
            tag: None,
            archived: false,
        }
    }
}

/// Order mixed UUIDv7 and legacy directories by creation time, newest first.
/// Untimed names follow dated sessions. IDs break ties without reading activity.
pub fn newest_session_first(left: &str, right: &str) -> std::cmp::Ordering {
    parse_session_id_created_at(right)
        .cmp(&parse_session_id_created_at(left))
        .then_with(|| right.cmp(left))
}

/// UTC creation time encoded by a UUIDv7 or a legacy timestamp session ID.
/// Hand-named imports may carry no time at all.
pub fn parse_session_id_created_at(session_id: &str) -> Option<DateTime<Utc>> {
    if let Ok(id) = uuid::Uuid::parse_str(session_id) {
        if id.get_version_num() != 7 {
            return None;
        }
        let (seconds, nanos) = id.get_timestamp()?.to_unix();
        return DateTime::from_timestamp(seconds.try_into().ok()?, nanos);
    }
    // Strip a trailing `_<digits>` collision suffix. The mint side
    // never embeds an underscore in the timestamp portion so an
    // underscore unambiguously marks the suffix boundary; we still
    // require the suffix to be all digits to avoid misclassifying
    // an unexpected stem shape as a collision.
    let stem = match session_id.rsplit_once('_') {
        Some((prefix, suffix))
            if !suffix.is_empty() && suffix.chars().all(|c| c.is_ascii_digit()) =>
        {
            prefix
        }
        _ => session_id,
    };
    NaiveDateTime::parse_from_str(stem, "%Y-%m-%d-%H-%M-%S-%3f")
        .ok()
        .map(|naive| naive.and_utc())
}

/// Return the text from the first [`UserContent::Text`] block in
/// `content`, if any: the user-input text of a preview.
fn first_user_text(content: &[UserContent]) -> Option<String> {
    content.iter().find_map(|b| match b {
        UserContent::Text(t) => {
            let trimmed = t.text.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use crate::log::test_support::message_entry;
    use std::fs::File;

    use crate::GoalRecord;
    use crate::jsonl::ARCHIVED_SIDECAR;
    use aj_agent::events::AgentId;
    use aj_agent::goal::GoalStatus;
    use aj_agent::message::AgentMessage;
    use aj_models::types::{
        AssistantContent, AssistantMessage, Message, TextContent, ToolCall, ToolResultMessage,
        UserMessage,
    };
    use tempfile::TempDir;

    use super::*;
    use crate::log::SessionLog;

    /// Store a session under `id`: one message.
    fn stored_session(persistence: &ProjectSessions, id: &str) {
        let record = LogEntry {
            id: "root".into(),
            parent_id: None,
            timestamp: None,
            thread: ThreadKind::Main,
            agent_id: None,
            entry: LogEntryKind::Message {
                message: AgentMessage::wire(Message::User(UserMessage::text("hello"))),
            },
        };
        let mut store = persistence.sqlite_writer().expect("open the database");
        let (now, none) = (Utc::now(), Default::default());
        crate::jsonl::import_entries(&mut store, id, &[record], now, &none)
            .expect("store the session");
    }

    /// A stored session's tag round-trips, and clearing removes it. A
    /// session the store does not hold has nowhere to keep one.
    #[test]
    fn a_tag_round_trips_and_clears() {
        let (dir, persistence) = fixture();
        let id = "2024-01-01-00-00-00";

        assert!(
            persistence.write_tag(id, Some("fix-auth")).is_err(),
            "a label was accepted for a session that is not stored",
        );
        assert!(persistence.write_archived(id, true).is_err());
        assert!(!persistence.sqlite_path().exists() && !dir.path().join("meta").exists());
        stored_session(&persistence, id);
        assert_eq!(persistence.read_tag(id).expect("read"), None, "untagged");

        persistence.write_tag(id, Some("fix-auth")).expect("write");
        assert_eq!(
            persistence.read_tag(id).expect("read"),
            Some("fix-auth".to_string()),
        );

        persistence.write_tag(id, Some("renamed")).expect("rewrite");
        assert_eq!(
            persistence.read_tag(id).expect("read"),
            Some("renamed".to_string()),
            "a second write replaces the first",
        );

        persistence.write_tag(id, None).expect("clear");
        assert_eq!(persistence.read_tag(id).expect("read"), None);
        persistence
            .write_tag(id, None)
            .expect("clearing an untagged session is not an error");
    }

    /// An id the grammar rejects never becomes a path, on the write side as
    /// much as the read side. The write says so rather than reporting a
    /// success it did not have: a caller that believed it would put a label on
    /// a row the store cannot carry.
    #[test]
    fn an_invalid_id_touches_no_file() {
        let (dir, persistence) = fixture();
        for id in ["../escape", "with/slash", ""] {
            assert!(
                matches!(
                    persistence.write_tag(id, Some("nope")),
                    Err(SessionError::InvalidSessionId(named)) if named == id,
                ),
                "{id:?} is refused rather than silently dropped",
            );
            // Clearing is refused on the same terms: it is a write too.
            assert!(persistence.write_tag(id, None).is_err());
            assert_eq!(persistence.read_tag(id).expect("read"), None);
            assert!(
                matches!(
                    persistence.write_archived(id, true),
                    Err(SessionError::InvalidSessionId(named)) if named == id,
                ),
                "{id:?} is refused by the archived write as well",
            );
            assert!(persistence.write_archived(id, false).is_err());
            assert!(!persistence.read_archived(id).expect("read"));
        }
        assert!(
            !dir.path().join("meta").exists(),
            "no sidecar directory was created for a rejected id",
        );
    }

    /// A session file that was never imported is a row with its id and the
    /// file's modification time. Nothing else is read from it or its
    /// sidecars, except whether it is archived, and nothing is written.
    /// Opening it makes it a stored session with everything the file and
    /// sidecars held.
    #[test]
    fn an_unimported_session_is_a_thin_row_until_it_is_opened() {
        let (dir, persistence) = fixture();
        let (id, path) = legacy_session(&persistence, "hello", "hi");
        let meta = dir.path().join("meta");
        std::fs::create_dir_all(&meta).expect("meta");
        std::fs::write(meta.join(format!("{id}.tag")), "fix-auth\n").expect("label");
        mark_archived(&persistence, &id);
        let files = || {
            let mut files = Vec::new();
            for dir in [dir.path().to_path_buf(), meta.clone()] {
                for entry in std::fs::read_dir(dir).expect("read the directory") {
                    let path = entry.expect("entry").path();
                    let kept = ["jsonl", "tag", "archived"];
                    if kept
                        .iter()
                        .any(|kind| path.extension().is_some_and(|e| e == *kind))
                    {
                        files.push((path.clone(), std::fs::read(&path).expect("read")));
                    }
                }
            }
            files.sort();
            files
        };
        let before = files();
        assert_eq!(before.len(), 3, "the session file and its two sidecars");

        let rows = persistence.list_sessions().expect("list");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].session_id, id);
        assert_eq!(rows[0].last_seq, None);
        assert!(!rows[0].is_stored());
        let modified: DateTime<Utc> = std::fs::metadata(&path)
            .and_then(|file| file.modified())
            .expect("the file's modification time")
            .into();
        assert_eq!(rows[0].modified_at, modified);

        assert!(
            persistence
                .session_preview(&id, &|| false)
                .expect("ask for a preview")
                .is_none()
        );
        assert_eq!(persistence.read_tag(&id).expect("tag"), None);
        let listed = persistence.listing().expect("listing");
        assert_eq!(listed.len(), 1);
        assert!(!listed[0].metadata.is_stored());
        assert_eq!(listed[0].tag, None, "the label sidecar is not read");
        assert!(listed[0].archived, "the marker is");
        let mut history = Vec::new();
        crate::prompt_history::recent_history_streaming(
            &persistence,
            false,
            10,
            &|| false,
            &mut |p| history = p,
        )
        .unwrap();
        assert!(history.is_empty());
        assert!(persistence.read_entries(&id).is_err());

        for refused in [
            persistence.write_tag(&id, Some("renamed")),
            persistence.write_tag(&id, None),
            persistence.write_archived(&id, false),
            persistence.write_archived(&id, true),
        ] {
            let error = refused.expect_err("a write to a session that is not stored");
            assert!(matches!(&error, SessionError::NotStored(named) if *named == id));
            assert!(error.to_string().contains("open it first"), "{error}");
        }
        assert!(!persistence.sqlite_path().exists(), "nothing was stored");
        let exported = persistence
            .export_jsonl(&id, &dir.path().join("exported"))
            .expect("export the session from its file");
        assert_eq!(
            serde_json::to_value(crate::read_jsonl(&exported).expect("read the export")).unwrap(),
            serde_json::to_value(crate::read_jsonl(&path).expect("read the source")).unwrap(),
        );

        let log = SessionLog::resume(&persistence, &id).expect("open the session");
        drop(log);
        assert_eq!(files(), before, "the files are never written");

        let rows = persistence.list_sessions().expect("list");
        assert_eq!(rows.len(), 1, "the file is not a second session");
        assert!(rows[0].is_stored());
        let preview = preview_of(&persistence, &id);
        assert_eq!(preview.first_user_message.as_deref(), Some("hello"));
        assert_eq!(preview.message_count, 2);
        assert_eq!(preview.tag.as_deref(), Some("fix-auth"));
        assert!(preview.archived);
        let listed = persistence.listing().expect("listing");
        assert_eq!(listed.len(), 1, "the file is not a second row");
        assert!(listed[0].metadata.is_stored());
        assert_eq!(listed[0].tag.as_deref(), Some("fix-auth"));
        assert!(listed[0].archived);
        crate::prompt_history::recent_history_streaming(
            &persistence,
            false,
            10,
            &|| false,
            &mut |p| history = p,
        )
        .unwrap();
        assert_eq!(history.len(), 1);

        // The database is the session now, and the marker kept beside the
        // file says nothing.
        persistence.write_archived(&id, false).expect("unarchive");
        assert!(
            persistence
                .listing()
                .expect("archived")
                .iter()
                .all(|row| !row.archived)
        );
        assert_eq!(files(), before);
    }

    /// The archived bit of a stored session round-trips. Setting it twice
    /// is the same answer, and so is clearing a session that was never
    /// archived: the caller states the bit it wants rather than toggling
    /// one.
    #[test]
    fn an_archived_bit_round_trips_and_clears() {
        let (dir, persistence) = fixture();
        let id = "2024-01-01-00-00-00";
        stored_session(&persistence, id);
        assert!(!persistence.read_archived(id).expect("read"));

        for _ in 0..2 {
            persistence.write_archived(id, true).expect("archive");
            assert!(persistence.read_archived(id).expect("read"));
        }
        for _ in 0..2 {
            persistence.write_archived(id, false).expect("unarchive");
            assert!(!persistence.read_archived(id).expect("read"));
        }
        assert!(!dir.path().join("meta").exists(), "no sidecar is written");
    }

    /// Archiving keeps the label. The combined listing carries both facts.
    #[test]
    fn the_archived_bit_and_the_label_are_independent() {
        let (_dir, persistence) = fixture();
        let tagged = "2024-01-01-00-00-00";
        let archived = "2024-01-02-00-00-00";
        stored_session(&persistence, tagged);
        stored_session(&persistence, archived);
        persistence
            .write_tag(tagged, Some("fix-auth"))
            .expect("tag");
        persistence.write_archived(tagged, true).expect("archive");
        persistence.write_archived(archived, true).expect("archive");

        assert_eq!(
            persistence.read_tag(tagged).expect("read"),
            Some("fix-auth".to_string()),
            "archiving a session leaves its label alone",
        );
        assert!(
            !persistence
                .read_archived("2024-01-03-00-00-00")
                .expect("read"),
            "and a session nobody archived is not archived",
        );

        let ids = |mut ids: Vec<String>| -> Vec<String> {
            ids.sort();
            ids
        };
        assert_eq!(
            ids(persistence
                .listing()
                .expect("listing")
                .into_iter()
                .filter(|session| session.tag.is_some())
                .map(|session| session.metadata.session_id)
                .collect()),
            vec![tagged.to_string()],
            "the listing reports a label for the labelled session only",
        );
        assert_eq!(
            ids(persistence
                .listing()
                .expect("enumerate")
                .into_iter()
                .filter(|row| row.archived)
                .map(|row| row.metadata.session_id)
                .collect::<Vec<_>>()),
            vec![tagged.to_string(), archived.to_string()],
            "and the listing marks the archived sessions",
        );
    }

    /// Enumerating the archived session files is one directory read that
    /// opens no file, and a store with nothing archived does not even have
    /// the directory. A stray in `meta/` is not the bit, and neither is a
    /// directory named like a sidecar, which the import does not read as
    /// archived either.
    #[test]
    fn enumerating_archived_finds_the_sidecars_that_exist() {
        let (dir, persistence) = fixture();
        assert!(
            persistence
                .listing()
                .expect("enumerate")
                .iter()
                .all(|row| !row.archived),
            "an unarchived store has no meta directory and nothing archived",
        );

        for id in ["2024-01-01-00-00-00", "2024-01-02-00-00-00"] {
            legacy_file(&persistence, id);
        }
        let meta = dir.path().join("meta");
        std::fs::create_dir_all(&meta).expect("meta");
        std::fs::write(meta.join("notes.txt"), "not a sidecar").expect("write");
        std::fs::write(meta.join("with slash.archived"), "invalid id").expect("write");
        std::fs::create_dir_all(meta.join("2024-01-01-00-00-00.archived")).expect("a directory");

        assert!(
            persistence
                .listing()
                .expect("enumerate")
                .iter()
                .all(|row| !row.archived),
            "none of those is an archived session",
        );
        mark_archived(&persistence, "2024-01-02-00-00-00");
        mark_archived(&persistence, "2024-01-03-00-00-00");
        let found = persistence
            .listing()
            .expect("enumerate")
            .into_iter()
            .filter(|row| row.archived)
            .map(|row| row.metadata.session_id)
            .collect::<Vec<_>>();
        assert_eq!(
            found.iter().map(String::as_str).collect::<Vec<_>>(),
            vec!["2024-01-02-00-00-00"],
            "a marker without its session file is not a session",
        );
    }

    /// A listing never shows a row that mixes two states of its session.
    /// An import commits a session's entries, label and archived bit in
    /// one transaction, so while imports run every row is either the file
    /// as it was, with no label, or the whole stored session.
    #[test]
    fn a_listing_row_is_one_state_of_its_session() {
        let (dir, persistence) = fixture();
        let meta = dir.path().join("meta");
        std::fs::create_dir_all(&meta).expect("meta");
        let ids: Vec<String> = (0..40)
            .map(|_| {
                let (id, _) = legacy_session(&persistence, "hello", "hi");
                std::fs::write(meta.join(format!("{id}.tag")), "fix-auth\n").expect("label");
                mark_archived(&persistence, &id);
                id
            })
            .collect();
        let whole = |listed: &[SessionListing]| {
            assert_eq!(listed.len(), ids.len(), "every session is one row");
            for session in listed {
                let stored = session.metadata.is_stored();
                assert_eq!(
                    (session.tag.as_deref(), session.archived),
                    (stored.then_some("fix-auth"), true),
                    "{} is stored: {stored}",
                    session.metadata.session_id,
                );
            }
            listed.iter().all(|session| session.metadata.is_stored())
        };
        assert!(!whole(&persistence.listing().expect("listing")));

        std::thread::scope(|scope| {
            let importer = scope.spawn(|| {
                for id in &ids {
                    persistence.migrate_jsonl(id).expect("import");
                }
            });
            while !importer.is_finished() {
                whole(&persistence.listing().expect("listing"));
            }
        });
        assert!(whole(&persistence.listing().expect("listing")));
    }

    /// Give the session file of `id` an archive marker, as a build from
    /// before the database left one.
    fn mark_archived(persistence: &ProjectSessions, id: &str) {
        let meta = crate::jsonl::Directory(persistence.sessions_dir()).meta_dir();
        std::fs::create_dir_all(&meta).expect("meta");
        std::fs::write(meta.join(format!("{id}.{ARCHIVED_SIDECAR}")), "").expect("mark");
    }

    /// Make `id` a JSONL session that has not been imported, so its label
    /// and archive marker live in sidecars.
    fn legacy_file(persistence: &ProjectSessions, id: &str) {
        std::fs::write(crate::legacy::session_path(persistence, id), "")
            .expect("write the session file");
    }

    /// A JSONL session holding one exchange. Returns its id and path.
    fn legacy_session(persistence: &ProjectSessions, u: &str, a: &str) -> (String, PathBuf) {
        crate::log::test_support::jsonl_session(persistence, |log| {
            append_user_then_assistant(log, u, a)
        })
    }

    /// Build a `ProjectSessions` against a fresh temp dir.
    fn fixture() -> (TempDir, ProjectSessions) {
        let dir = TempDir::new().expect("temp dir");
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        (dir, persistence)
    }

    /// The uncancelled preview of `session_id`, which the test expects to exist.
    fn preview_of(persistence: &ProjectSessions, session_id: &str) -> SessionPreview {
        persistence
            .session_preview(session_id, &|| false)
            .expect("read the preview")
            .expect("an uncancelled read yields a preview")
    }

    fn user_msg(text: &str) -> AgentMessage {
        AgentMessage::wire(Message::User(UserMessage::text(text)))
    }

    fn assistant_text(text: &str) -> AgentMessage {
        AgentMessage::wire(Message::Assistant(AssistantMessage {
            content: vec![AssistantContent::Text(TextContent {
                text: text.to_string(),
                text_signature: None,
            })],
            ..AssistantMessage::empty()
        }))
    }

    fn goal(objective: &str) -> GoalRecord {
        GoalRecord {
            id: "goal-1".into(),
            objective: objective.into(),
            status: GoalStatus::Active,
            token_budget: None,
        }
    }

    /// Append one user-text message and one assistant-text message
    /// through the production append path.
    fn append_user_then_assistant(log: &mut SessionLog, u: &str, a: &str) {
        log.append(AgentId::Main, message_entry(user_msg(u)))
            .expect("append user");
        log.append(AgentId::Main, message_entry(assistant_text(a)))
            .expect("append assistant");
    }

    #[test]
    fn session_preview_rejects_paths_and_drops_cancelled_reads() {
        let (_dir, persistence) = fixture();
        for id in ["../outside", "a/b", ""] {
            assert!(matches!(
                persistence.session_preview(id, &|| false),
                Err(SessionError::InvalidSessionId(_))
            ));
        }
        let mut log = SessionLog::create(&persistence).expect("log");
        append_user_then_assistant(&mut log, "hello", "reply");
        let polls = std::cell::Cell::new(0);
        let preview = persistence
            .session_preview(log.session_id(), &|| {
                polls.set(polls.get() + 1);
                polls.get() > 1
            })
            .expect("read");
        assert!(polls.get() > 1, "cancelled within the reader");
        assert!(preview.is_none(), "no partial preview escapes");
    }

    #[test]
    fn session_preview_captures_first_user_message_and_count() {
        let (_dir, persistence) = fixture();

        let mut log = SessionLog::create(&persistence).expect("create");
        append_user_then_assistant(&mut log, "hello world", "hi there");

        // A second message on the main thread so the count crosses 2.
        log.append(AgentId::Main, message_entry(user_msg("follow-up")))
            .expect("append second user");

        let p = preview_of(&persistence, log.session_id());
        assert_eq!(p.session_id, log.session_id());
        assert_eq!(p.message_count, 3);
        assert_eq!(p.first_user_message.as_deref(), Some("hello world"));
    }

    #[test]
    fn previews_fall_back_to_first_nonempty_goal_objective() {
        let (_dir, persistence) = fixture();
        let mut log = SessionLog::create(&persistence).expect("create");
        for objective in [None, Some(""), Some(" \n ")] {
            log.append(
                AgentId::Main,
                LogEntryKind::GoalChange {
                    goal: objective.map(goal),
                },
            )
            .expect("goal");
        }
        {
            let p = preview_of(&persistence, log.session_id());
            assert_eq!(p.first_user_message, None);
            assert_eq!(p.message_count, 0);
            assert_eq!(p.last_message_at, p.modified);
        }

        log.append(
            AgentId::Main,
            LogEntryKind::GoalChange {
                goal: Some(goal("  Repair login\nKeep compatibility  ")),
            },
        )
        .expect("submitted goal");
        {
            let p = preview_of(&persistence, log.session_id());
            assert_eq!(
                p.first_user_message.as_deref(),
                Some("Repair login\nKeep compatibility")
            );
            assert_eq!(p.message_count, 0, "an objective is not a message");
            assert_eq!(p.last_message_at, p.modified);
        }

        log.append(
            AgentId::Main,
            message_entry(AgentMessage::internal_context("Pursue the goal".into())),
        )
        .expect("internal context");
        let head = log.head().unwrap().clone();
        log.start_run(
            1,
            head,
            message_entry(user_msg("Inspect one file for the parent agent")),
        )
        .expect("delegated task prompt");
        let before = persistence
            .session_preview(log.session_id(), &|| false)
            .expect("read")
            .expect("preview");
        log.append(
            AgentId::Main,
            LogEntryKind::GoalChange {
                goal: Some(goal("Edited objective")),
            },
        )
        .expect("edit goal");
        log.append(AgentId::Main, LogEntryKind::GoalChange { goal: None })
            .expect("clear goal");
        {
            let p = preview_of(&persistence, log.session_id());
            assert_eq!(
                p.first_user_message.as_deref(),
                Some("Repair login\nKeep compatibility"),
                "internal context, delegated tasks, edits and clears do not replace the objective"
            );
            assert_eq!(
                p.message_count, 2,
                "only internal context and the task are messages"
            );
            assert_eq!(p.last_message_at, before.last_message_at);
        }
    }

    #[test]
    fn previews_prefer_genuine_user_text_over_goal_objectives_in_either_order() {
        for goal_first in [true, false] {
            let (_dir, persistence) = fixture();
            let mut log = SessionLog::create(&persistence).expect("create");
            log.append(
                AgentId::Main,
                message_entry(AgentMessage::internal_context("Pursue the goal".into())),
            )
            .expect("internal context");
            if goal_first {
                log.append(
                    AgentId::Main,
                    LogEntryKind::GoalChange {
                        goal: Some(goal("Repair login")),
                    },
                )
                .expect("goal");
            }
            append_user_then_assistant(&mut log, "  Focus on the timeout  ", "Understood");
            if !goal_first {
                log.append(
                    AgentId::Main,
                    LogEntryKind::GoalChange {
                        goal: Some(goal("Repair login")),
                    },
                )
                .expect("goal");
            }
            log.append(AgentId::Main, message_entry(user_msg("Second user prompt")))
                .expect("follow-up");
            {
                let p = preview_of(&persistence, log.session_id());
                assert_eq!(
                    p.first_user_message.as_deref(),
                    Some("Focus on the timeout")
                );
                assert_eq!(p.message_count, 4);
            }
        }
    }

    /// A file whose stem is not a session id is not a session: the store can
    /// never be asked about it again (the grammar rejects the id at every
    /// lookup), so a row for it would be a directory entry nothing resolves.
    #[test]
    fn enumeration_skips_a_stem_that_is_not_a_session_id() {
        let (_dir, persistence) = fixture();
        let mut log = SessionLog::create(&persistence).expect("create");
        append_user_then_assistant(&mut log, "hello", "hi");
        let real = log.session_id().to_string();
        drop(log);
        for stem in ["not a session", "sneaky.name", "héllo"] {
            std::fs::write(
                persistence.sessions_dir().join(format!("{stem}.jsonl")),
                "{}\n",
            )
            .expect("write a stray log");
        }

        let listed: Vec<String> = persistence
            .list_sessions()
            .expect("enumerate")
            .into_iter()
            .map(|metadata| metadata.session_id)
            .collect();
        assert_eq!(listed, vec![real]);
    }

    /// The single-id membership primitive: one `stat`, and nothing at all for
    /// an id the grammar rejects.
    ///
    /// The traversal case puts a real, readable log where the id points, so
    /// the refusal has to come from the grammar rather than from the file not
    /// being there.
    #[test]
    fn session_metadata_answers_one_id_and_refuses_a_traversal() {
        // A store one level down, so the traversal target below still lives
        // inside the temp dir.
        let dir = TempDir::new().expect("temp dir");
        let persistence = ProjectSessions::new(dir.path().join("sessions"));
        let (session_id, _) = legacy_session(&persistence, "hello", "hi");

        let metadata = persistence
            .session_metadata(&session_id)
            .expect("the stat succeeded")
            .expect("the log is there");
        assert_eq!(metadata.session_id, session_id);
        assert!(!metadata.is_stored());

        assert!(
            persistence
                .session_metadata("2026-01-01-00-00-00-000")
                .expect("a missing log is not a failure")
                .is_none(),
        );

        // A readable log one directory up from the store. Only the grammar
        // stands between the id that names it and a `stat` that resolves.
        std::fs::create_dir_all(dir.path().join("elsewhere")).expect("sibling dir");
        std::fs::write(dir.path().join("elsewhere/reachable.jsonl"), "{}\n")
            .expect("a log outside the store");
        assert!(
            dir.path().join("elsewhere/reachable.jsonl").is_file(),
            "the traversal target is really there",
        );
        for id in ["../elsewhere/reachable", "..", ""] {
            assert!(
                persistence
                    .session_metadata(id)
                    .expect("a rejected id is not a failure")
                    .is_none(),
                "{id:?} resolved to a file",
            );
        }
    }

    /// Restores a path's permissions when it goes out of scope.
    ///
    /// A test that drops permission bits and restores them at the end leaves
    /// the directory unsearchable if an assertion between the two panics, and
    /// then the `TempDir` cannot be removed either. Ownership is the fix: the
    /// restore rides on unwinding.
    #[cfg(unix)]
    struct PermissionGuard {
        path: PathBuf,
        restore: fs::Permissions,
    }

    #[cfg(unix)]
    impl PermissionGuard {
        /// Drop every permission bit on `path`, restoring on drop.
        fn seal(path: &Path) -> Self {
            use std::os::unix::fs::PermissionsExt;

            let restore = fs::metadata(path)
                .expect("stat before sealing")
                .permissions();
            fs::set_permissions(path, fs::Permissions::from_mode(0o000))
                .expect("drop the permission bits");
            Self {
                path: path.to_path_buf(),
                restore,
            }
        }
    }

    #[cfg(unix)]
    impl Drop for PermissionGuard {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.path, self.restore.clone());
        }
    }

    /// The default pick passes over an archived session, and archiving is not
    /// closing: the row still lists, and only the pick filters. Bare `aj connect` already reads its peer's rows this way, and
    /// this is the local analogue.
    #[test]
    fn the_default_pick_passes_over_an_archived_session() {
        let (_dir, persistence) = fixture();
        let (older, _) = legacy_session(&persistence, "older", "hi");

        // The younger log is written by hand rather than minted: ids come from
        // the clock, so two creates inside one test can collide, and the
        // enumeration orders by id. A file has to exist for the id to list,
        // and a fresh log writes nothing until its first append.
        let newer = "2999-01-01-00-00-00-000";
        std::fs::copy(
            persistence.sessions_dir().join(format!("{older}.jsonl")),
            persistence.sessions_dir().join(format!("{newer}.jsonl")),
        )
        .expect("write a younger log");

        assert_eq!(
            persistence.get_latest_session_id().expect("pick"),
            Some(newer.to_string()),
            "the younger session is the default pick",
        );

        mark_archived(&persistence, newer);
        assert_eq!(
            persistence.get_latest_session_id().expect("pick"),
            Some(older.clone()),
            "archiving the younger one hands the pick to the older",
        );
        assert_eq!(
            persistence.list_sessions().expect("list").len(),
            2,
            "and the listing still lists both, because only the pick filters",
        );

        mark_archived(&persistence, &older);
        assert_eq!(
            persistence.get_latest_session_id().expect("pick"),
            None,
            "with every session put away the pick is empty, as against an empty store",
        );
    }

    /// An archive set that cannot be read is not an empty archive set.
    ///
    /// The unnamed pick is control flow, so a lost archived bit does not
    /// degrade the answer, it inverts it: the session the store was told to
    /// put away is exactly the one handed back. A listing may show its rows
    /// without the bit and still be worth showing. This branch may not.
    #[cfg(unix)]
    #[test]
    fn the_default_pick_raises_when_the_archive_set_cannot_be_read() {
        let (_dir, persistence) = fixture();
        let (older, _) = legacy_session(&persistence, "older", "hi");
        let newer = "2999-01-01-00-00-00-000";
        std::fs::copy(
            persistence.sessions_dir().join(format!("{older}.jsonl")),
            persistence.sessions_dir().join(format!("{newer}.jsonl")),
        )
        .expect("write a younger log");
        mark_archived(&persistence, newer);

        let meta = crate::jsonl::Directory(persistence.sessions_dir()).meta_dir();
        let pick = {
            let _sealed = PermissionGuard::seal(&meta);
            if fs::read_dir(&meta).is_ok() {
                // Root ignores the read bit, so the failure this test is about
                // cannot be produced. Skipping beats asserting something that
                // cannot fail.
                return;
            }
            persistence.get_latest_session_id()
        };

        assert!(
            pick.is_err(),
            "an unreadable archive set must raise rather than hand back {newer}: {pick:?}",
        );

        assert_eq!(
            persistence.get_latest_session_id().expect("pick"),
            Some(older),
            "and the pick is answerable again once the set can be read",
        );
    }

    /// A sidecar the store cannot stat is not a sidecar that is gone.
    ///
    /// The directory read succeeding is not the whole answer: the archived bit
    /// is one `stat` per sidecar, and a permission denial or an I/O error
    /// there loses exactly the bit that decides which session the user gets.
    /// Only `NotFound` means the sidecar vanished between the read and the
    /// stat, which is a session unarchived as of this read.
    #[cfg(unix)]
    #[test]
    fn the_default_pick_raises_when_one_sidecar_cannot_be_stat_ed() {
        let (_dir, persistence) = fixture();
        let (older, _) = legacy_session(&persistence, "older", "hi");
        let newer = "2999-01-01-00-00-00-000";
        std::fs::copy(
            persistence.sessions_dir().join(format!("{older}.jsonl")),
            persistence.sessions_dir().join(format!("{newer}.jsonl")),
        )
        .expect("write a younger log");
        mark_archived(&persistence, newer);

        // The sidecar is replaced by a symlink into a directory that cannot be
        // searched, so `meta/` still reads and only this entry's stat fails.
        // A dangling symlink would be NotFound, which is the case that
        // legitimately means "gone".
        let sidecar = crate::jsonl::Directory(persistence.sessions_dir())
            .meta_dir()
            .join(format!("{newer}.{ARCHIVED_SIDECAR}"));
        let vault = persistence.sessions_dir().join("vault");
        std::fs::create_dir(&vault).expect("vault");
        let hidden = vault.join("target");
        std::fs::write(&hidden, b"").expect("target");
        std::fs::remove_file(&sidecar).expect("drop the real sidecar");
        std::os::unix::fs::symlink(&hidden, &sidecar).expect("symlink the sidecar");
        let _sealed = PermissionGuard::seal(&vault);
        if fs::metadata(&sidecar).is_ok() {
            // Root ignores the search bit, so the failure this test is about
            // cannot be produced. Skipping beats asserting something that
            // cannot fail.
            return;
        }

        let pick = persistence.get_latest_session_id();
        assert!(
            pick.is_err(),
            "a sidecar that cannot be stat-ed must raise rather than read as unarchived: {pick:?}",
        );
    }

    /// Listing is a names-and-stats operation. A validly named `.jsonl` is a
    /// session regardless of its contents, while unrelated files and
    /// directories remain outside the store.
    #[test]
    fn listing_does_not_parse_session_contents() {
        let (_dir, persistence) = fixture();
        let mut log = SessionLog::create(&persistence).expect("create");
        append_user_then_assistant(&mut log, "hello", "hi");
        let session_id = log.session_id().to_string();
        drop(log);
        let malformed = persistence
            .sessions_dir()
            .join("2000-01-01-00-00-00-000.jsonl");
        std::fs::write(&malformed, "not json at all\n").expect("write a malformed log");
        // Neither an unrelated extension nor a directory is a session.
        std::fs::write(persistence.sessions_dir().join("host-id"), "id\n").expect("write");
        std::fs::create_dir(persistence.sessions_dir().join("nested.jsonl")).expect("mkdir");

        let listed: Vec<String> = persistence
            .list_sessions()
            .expect("list")
            .into_iter()
            .map(|metadata| metadata.session_id)
            .collect();
        assert_eq!(
            listed,
            vec![session_id.clone(), "2000-01-01-00-00-00-000".to_string()],
            "both session files are listed, latest first",
        );
    }

    /// Listing never opens a log, which is what the host's directory build
    /// depends on: an unreadable log is still a session.
    #[cfg(unix)]
    #[test]
    fn listing_opens_no_log() {
        use std::os::unix::fs::PermissionsExt;

        let (_dir, persistence) = fixture();
        let (session_id, path) = legacy_session(&persistence, "hello", "hi");

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000))
            .expect("drop the read bit");
        if File::open(&path).is_ok() {
            // Root ignores the permission bits, so there is nothing to prove
            // here. Skipping beats asserting something that cannot fail.
            return;
        }

        let listed: Vec<String> = persistence
            .list_sessions()
            .expect("list")
            .into_iter()
            .map(|metadata| metadata.session_id)
            .collect();
        assert_eq!(
            listed,
            vec![session_id.clone()],
            "a log nothing can open is still listed, so nothing opened it",
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))
            .expect("restore the read bit");
    }

    /// A preview carries the label its session's sidecar holds, and only that
    /// session's.
    #[test]
    fn previews_carry_the_labels_the_sidecars_hold() {
        let (_dir, persistence) = fixture();
        let mut ids = Vec::new();
        for i in 0..3 {
            let mut log = SessionLog::create(&persistence).expect("create");
            append_user_then_assistant(&mut log, &format!("prompt {i}"), &format!("reply {i}"));
            ids.push(log.session_id().to_string());
        }
        persistence
            .write_tag(&ids[1], Some("fix-auth"))
            .expect("write");

        let labels: Vec<Option<String>> = ids
            .iter()
            .map(|id| preview_of(&persistence, id).tag)
            .collect();
        assert_eq!(labels, vec![None, Some("fix-auth".to_string()), None]);
    }

    /// A preview carries the archived bit off its session's sidecar. It is the
    /// only place a preview can learn the bit: the per-file walk reads the
    /// log, which never held it.
    #[test]
    fn previews_carry_the_archived_bit() {
        let (_dir, persistence) = fixture();
        let mut ids = Vec::new();
        for i in 0..2 {
            let mut log = SessionLog::create(&persistence).expect("create");
            append_user_then_assistant(&mut log, &format!("prompt {i}"), &format!("reply {i}"));
            ids.push(log.session_id().to_string());
        }
        persistence.write_archived(&ids[1], true).expect("archive");

        let archived: Vec<bool> = ids
            .iter()
            .map(|id| preview_of(&persistence, id).archived)
            .collect();
        assert_eq!(archived, vec![false, true]);
    }

    #[test]
    fn session_preview_ignores_non_user_first_messages() {
        let (_dir, persistence) = fixture();
        let mut log = SessionLog::create(&persistence).expect("create");
        // First message is a tool_result (not a user prompt). The
        // preview should leave `first_user_message` at `None`.
        log.append(
            AgentId::Main,
            message_entry(AgentMessage::wire(Message::ToolResult(
                ToolResultMessage::text("x", "ping", "ok", false),
            ))),
        )
        .expect("append");

        let p = preview_of(&persistence, log.session_id());
        assert!(p.first_user_message.is_none());
        assert_eq!(p.message_count, 1);
    }

    #[test]
    fn uuid_and_legacy_sessions_share_one_creation_order() {
        let older = "2026-01-01-00-00-00-000";
        let newer = "019fd7b5-3ec8-7b11-9e19-3ebae553af42";
        let newest = "2027-01-01-00-00-00-000";
        let mut ids = [older, newer, newest];
        ids.sort_by(|a, b| super::newest_session_first(a, b));
        assert_eq!(ids, [newest, newer, older]);
    }

    #[test]
    fn parse_session_id_created_at_round_trips_minted_id() {
        let parsed = super::parse_session_id_created_at("2025-05-11-14-22-03-512")
            .expect("known-good stem parses");
        let expected = chrono::NaiveDate::from_ymd_opt(2025, 5, 11)
            .unwrap()
            .and_hms_milli_opt(14, 22, 3, 512)
            .unwrap()
            .and_utc();
        assert_eq!(parsed, expected);
    }

    #[test]
    fn parse_session_id_created_at_strips_collision_suffix() {
        let suffix = super::parse_session_id_created_at("2025-05-11-14-22-03-512_3")
            .expect("suffixed stem parses");
        let bare = super::parse_session_id_created_at("2025-05-11-14-22-03-512")
            .expect("bare stem parses");
        assert_eq!(suffix, bare);
    }

    #[test]
    fn parse_session_id_created_at_returns_none_for_unrecognised_stem() {
        assert!(super::parse_session_id_created_at("custom-name").is_none());
        assert!(super::parse_session_id_created_at("").is_none());
        assert!(super::parse_session_id_created_at("2025-05-11-14-22-03-512_abc").is_none());
    }

    #[test]
    fn session_preview_populates_created_at_from_session_id() {
        let (_dir, persistence) = fixture();
        let mut log = SessionLog::create(&persistence).expect("create");
        append_user_then_assistant(&mut log, "hi", "ok");
        let session_id = log.session_id().to_string();

        let p = preview_of(&persistence, &session_id);
        let expected =
            super::parse_session_id_created_at(&session_id).expect("freshly-minted id parses");
        assert_eq!(p.created_at, expected);
    }

    #[test]
    fn session_preview_counts_tool_result_entries() {
        let (_dir, persistence) = fixture();
        let mut log = SessionLog::create(&persistence).expect("create");
        {
            log.append(AgentId::Main, message_entry(user_msg("hi")))
                .expect("u");
            log.append(
                AgentId::Main,
                message_entry(AgentMessage::wire(Message::Assistant(AssistantMessage {
                    content: vec![AssistantContent::ToolCall(ToolCall {
                        is_raw: false,
                        id: "tu-1".into(),
                        name: "ping".into(),
                        arguments: serde_json::json!({}),
                    })],
                    ..AssistantMessage::empty()
                }))),
            )
            .expect("a");
            log.append(
                AgentId::Main,
                message_entry(AgentMessage::wire(Message::ToolResult(
                    ToolResultMessage::text("tu-1", "ping", "ok", false),
                ))),
            )
            .expect("tr");
        }

        // Three wire-level messages: user, assistant, tool_result.
        assert_eq!(preview_of(&persistence, log.session_id()).message_count, 3);
    }
}
