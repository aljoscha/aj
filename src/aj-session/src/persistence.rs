//! Project-level session discovery.
//!
//! [`ProjectSessions`] is the owner of a project's sessions. It
//! lists them (for `aj list-threads` and `aj continue`), answers for one
//! session without opening it, and hands [`crate::log::ThreadLog`]
//! its connection to the database.
//!
//! SQLite alone supplies session discovery and metadata.

use chrono::{DateTime, NaiveDateTime, Utc};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::log::SessionError;

pub use crate::legacy::MigrationResult;

/// One project's sessions: where its database is, the project it is scoped
/// to, and the directory that holds its writer locks and any session file
/// that was never imported.
#[derive(Clone)]
pub struct ProjectSessions {
    sessions_dir: PathBuf,
    database_path: PathBuf,
    project_id: String,
    working_directory: Option<PathBuf>,
    pub(crate) foreign: bool,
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
            working_directory: None,
            foreign: false,
        }
    }

    /// The local directory for new conversations, explicit imports and the
    /// first resume of a pre-upgrade user thread in this project.
    pub fn with_working_directory(mut self, directory: PathBuf) -> Self {
        self.working_directory = Some(directory);
        self
    }

    pub(crate) fn default_directory(&self) -> Result<PathBuf, SessionError> {
        Ok(match &self.working_directory {
            Some(path) => path.clone(),
            None => std::env::current_dir()?,
        })
    }

    /// Read the recorded directory without opening or adopting the thread.
    pub fn thread_directory(
        &self,
        session: &str,
        thread: crate::ThreadId,
    ) -> Result<Option<PathBuf>, SessionError> {
        let store = self
            .sqlite_reader()?
            .ok_or_else(|| SessionError::NotStored(session.into()))?;
        Ok(store.thread_directory(session, thread)?)
    }

    pub fn project_id(&self) -> &str {
        &self.project_id
    }

    /// Reconstruct locks from trusted store paths and a single directory name.
    /// A sibling handle can restore known directories but must never adopt the
    /// launching project's directory on behalf of an older thread.
    fn scoped_to(&self, project: String) -> Result<Self, SessionError> {
        if project == self.project_id {
            return Ok(self.clone());
        }
        if Path::new(&project)
            .file_name()
            .and_then(|name| name.to_str())
            != Some(project.as_str())
            || project.contains('\0')
        {
            return Err(SessionError::Corrupt(
                "project identity is not a directory name".into(),
            ));
        }
        let root = self.sessions_dir.parent().unwrap_or(&self.sessions_dir);
        let mut owner = Self::for_project(self.database_path.clone(), root.join(&project), project);
        owner.foreign = true;
        Ok(owner)
    }

    /// Look up an exact session UUID across the store. The returned handle
    /// reads, writes and locks only in that session's project.
    pub fn owning_project(&self, session: &str) -> Result<Option<Self>, SessionError> {
        let Some(id) = crate::sqlite::canonical_uuid(session) else {
            return Ok(None);
        };
        let Some(store) = self.sqlite_reader()? else {
            return Ok(None);
        };
        store
            .session_project(id)?
            .map(|project| self.scoped_to(project))
            .transpose()
    }

    /// All sessions, each with its project, metadata and user threads in
    /// creation order, from one database snapshot. No transcript is opened.
    pub fn host_listing(&self) -> Result<Vec<HostListingRow>, SessionError> {
        let Some(store) = self.sqlite_reader()? else {
            return Ok(Vec::new());
        };
        let _snapshot = store.snapshot()?;
        Ok(store.host_listing()?)
    }

    /// The switcher's directory and previews from a single SQLite snapshot.
    /// Membership covers every project so UUID abbreviations are unambiguous.
    /// Read prompt text only for this project and explicitly attached sessions.
    /// Cancellation discards the entire response.
    pub fn thread_listing(
        &self,
        attached: &[String],
        cancel: &dyn Fn() -> bool,
    ) -> Result<(Vec<HostListingRow>, Vec<ThreadPreview>), SessionError> {
        if cancel() {
            return Ok(Default::default());
        }
        let Some(store) = self.sqlite_reader()? else {
            return Ok(Default::default());
        };
        let _snapshot = store.snapshot()?;
        let rows = store.host_listing()?;
        let previews = store.thread_previews(&rows, attached, cancel)?;
        if cancel() {
            return Ok(Default::default());
        }
        Ok((rows, previews))
    }

    /// Projects in this database, including the current project.
    pub fn projects(&self) -> Result<Vec<Self>, SessionError> {
        let mut projects = BTreeMap::from([(self.project_id.clone(), self.clone())]);
        if let Some(store) = self.sqlite_reader()? {
            for project in store.project_ids()? {
                projects.insert(project.clone(), self.scoped_to(project)?);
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
        let mut store =
            crate::sqlite::SqliteStore::open_project(&self.database_path, &self.project_id)?;
        store.destination = self.working_directory.clone();
        Ok(store)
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

    /// Set or clear original user thread's tag (the session display tag). Callers hold the session's
    /// lock, which is what orders two writers.
    ///
    /// A session the database does not hold is refused with
    /// [`SessionError::NotStored`]. A session
    /// that is not stored yet keeps its label with its log (see
    /// [`crate::ThreadLog::set_tag`]).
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

    /// Stored sessions, newest first. Reads no entries.
    pub fn list_sessions(&self) -> Result<Vec<SessionMetadata>, SessionError> {
        let mut sessions: Vec<_> = self.listing()?.into_iter().map(|s| s.metadata).collect();
        sessions.sort_by(|left, right| newest_session_first(&left.session_id, &right.session_id));
        Ok(sessions)
    }

    /// Session metadata, labels and archive state from one database snapshot.
    pub fn listing(&self) -> Result<Vec<SessionListing>, SessionError> {
        let Some(store) = self.sqlite_reader()? else {
            return Ok(Vec::new());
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
        Ok(stored)
    }

    /// Look up one session without enumerating the store.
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
        Ok(None)
    }

    /// Get the latest session ID, if any exist.
    ///
    /// Archived sessions are passed over. Archiving puts a session away
    /// without closing it, so an explicit id still resumes one; this is the
    /// thread that picks a session nobody named, which is where "put away"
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
            .min_by(|a, b| newest_session_first(a, b)))
    }
}

/// Project, session and user threads from the host's directory.
pub type HostListingRow = (String, SessionListing, Vec<crate::ThreadSummary>);

/// One session as a listing shows it: its row, its label and whether the
/// user put it away.
#[derive(Clone, Debug)]
pub struct SessionListing {
    pub metadata: SessionMetadata,
    /// `None` when the session has no label.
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
    /// When the stored session last changed.
    pub modified_at: DateTime<Utc>,
    /// Aggregate of the surviving Main clocks, not a cursor. Paired with
    /// `modified_at` this fingerprints the session for callers caching
    /// values derived from it.
    pub last_seq: u64,
}

impl SessionMetadata {
    /// The row of a stored session.
    pub fn new(session_id: String, modified_at: DateTime<Utc>, last_seq: u64) -> Self {
        Self {
            session_id,
            modified_at,
            last_seq,
        }
    }
}

/// Switcher facts for one selectable user thread. Only prompts authored
/// on that thread count, regardless of inherited or delegated work.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadPreview {
    pub session_id: String,
    pub thread: crate::ThreadId,
    pub created_at: DateTime<Utc>,
    pub prompt_count: usize,
    /// Full text of the first nonempty prompt, falling back to the first
    /// nonempty goal objective. A goal doesn't count as a prompt.
    pub first_prompt: Option<String>,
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

#[cfg(test)]
mod tests {
    use crate::log::test_support::message_entry;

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
    use crate::log::{LogEntry, LogEntryKind, ThreadKind, ThreadLog};

    /// Store a session under `id`: one message.
    fn stored_session(persistence: &ProjectSessions, id: &str) {
        let record = LogEntry {
            id: uuid::Uuid::now_v7().to_string(),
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
        let id = &uuid::Uuid::now_v7().to_string();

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

    #[test]
    fn only_explicit_migration_exposes_legacy_files_and_annotations() {
        let (dir, persistence) = fixture();
        let (id, _) = legacy_session(&persistence, "hello", "hi");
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

        assert!(persistence.list_sessions().unwrap().is_empty());
        assert!(persistence.listing().unwrap().is_empty());
        assert!(persistence.session_metadata(&id).unwrap().is_none());
        assert!(
            persistence
                .thread_listing(&[], &|| false)
                .unwrap()
                .1
                .is_empty()
        );
        assert!(persistence.get_latest_session_id().unwrap().is_none());
        assert!(persistence.user_threads(&id).unwrap().is_none());
        assert!(matches!(
            ThreadLog::resume(&persistence, &id),
            Err(SessionError::NotStored(_))
        ));
        assert!(matches!(
            persistence.export_jsonl(&id, &dir.path().join("exported")),
            Err(SessionError::NotStored(_))
        ));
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
        }
        assert!(!persistence.sqlite_path().exists(), "nothing was stored");
        assert_eq!(
            persistence.check_jsonl_migration(&id).unwrap(),
            MigrationResult::WouldImport
        );
        assert_eq!(
            persistence.migrate_jsonl(&id).unwrap(),
            MigrationResult::Imported
        );
        assert_eq!(
            persistence.migrate_jsonl(&id).unwrap(),
            MigrationResult::AlreadyImported
        );
        assert_eq!(
            persistence.check_jsonl_migration(&id).unwrap(),
            MigrationResult::AlreadyImported
        );
        let log = ThreadLog::resume(&persistence, &id).expect("open the session");
        drop(log);
        assert_eq!(files(), before, "the files are never written");

        let rows = persistence.list_sessions().expect("list");
        assert_eq!(rows.len(), 1, "the file is not a second session");
        let preview = preview_of(&persistence, &id);
        assert_eq!(preview.first_prompt.as_deref(), Some("hello"));
        assert_eq!(preview.prompt_count, 1);
        let listed = persistence.listing().expect("listing");
        assert_eq!(listed.len(), 1, "the file is not a second row");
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
        let id = &uuid::Uuid::now_v7().to_string();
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
        let tagged = &uuid::Uuid::now_v7().to_string();
        let archived = &uuid::Uuid::now_v7().to_string();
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
                .read_archived(&uuid::Uuid::now_v7().to_string())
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
            ids(vec![tagged.to_string(), archived.to_string()]),
            "and the listing marks the archived sessions",
        );
    }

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
            for session in listed {
                assert!(ids.contains(&session.metadata.session_id));
                assert_eq!(session.tag.as_deref(), Some("fix-auth"));
                assert!(session.archived);
            }
            listed.len() == ids.len()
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
    fn preview_of(persistence: &ProjectSessions, session_id: &str) -> ThreadPreview {
        persistence
            .thread_listing(&[], &|| false)
            .expect("read the previews")
            .1
            .into_iter()
            .find(|p| p.session_id == session_id)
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
    fn append_user_then_assistant(log: &mut ThreadLog, u: &str, a: &str) {
        log.append(AgentId::Main, message_entry(user_msg(u)))
            .expect("append user");
        log.append(AgentId::Main, message_entry(assistant_text(a)))
            .expect("append assistant");
    }

    #[test]
    fn a_bad_prompt_does_not_hide_other_threads() {
        let (_dir, store) = fixture();
        let mut log = ThreadLog::create(&store).unwrap();
        let tip = log
            .append(AgentId::Main, message_entry(user_msg("original")))
            .unwrap()
            .id;
        let child = log
            .fork(&tip, vec![message_entry(user_msg("healthy"))], None)
            .unwrap();
        let db = rusqlite::Connection::open(store.sqlite_path()).unwrap();
        assert_eq!(
            db.execute(
                "UPDATE entries SET entry='{}' WHERE thread=?1 AND type='user'",
                [log.thread_id().unwrap()]
            )
            .unwrap(),
            1
        );
        let (directory, previews) = store.thread_listing(&[], &|| false).unwrap();
        assert_eq!(directory[0].2.len(), 2);
        assert_eq!(previews.len(), 1);
        assert_eq!(previews[0].thread, child);
        assert_eq!(previews[0].first_prompt.as_deref(), Some("healthy"));
    }

    #[test]
    fn thread_listing_discards_cancelled_reads() {
        let (_dir, persistence) = fixture();
        let mut log = ThreadLog::create(&persistence).expect("log");
        append_user_then_assistant(&mut log, "hello", "reply");
        let polls = std::cell::Cell::new(0);
        let preview = persistence
            .thread_listing(&[], &|| {
                polls.set(polls.get() + 1);
                polls.get() > 1
            })
            .expect("read");
        assert!(polls.get() > 1, "cancelled within the reader");
        assert!(
            preview.0.is_empty() && preview.1.is_empty(),
            "no partial preview escapes"
        );
    }

    #[test]
    fn thread_preview_captures_first_prompt_and_count() {
        let (_dir, persistence) = fixture();

        let mut log = ThreadLog::create(&persistence).expect("create");
        append_user_then_assistant(&mut log, "hello world", "hi there");

        // A second message on the user thread so the count crosses 2.
        log.append(AgentId::Main, message_entry(user_msg("follow-up")))
            .expect("append second user");

        let p = preview_of(&persistence, log.session_id());
        assert_eq!(p.session_id, log.session_id());
        assert_eq!(p.prompt_count, 2);
        assert_eq!(p.first_prompt.as_deref(), Some("hello world"));
    }

    #[test]
    fn previews_fall_back_to_first_nonempty_goal_objective() {
        let (_dir, persistence) = fixture();
        let mut log = ThreadLog::create(&persistence).expect("create");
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
            assert_eq!(p.first_prompt, None);
            assert_eq!(p.prompt_count, 0);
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
                p.first_prompt.as_deref(),
                Some("Repair login\nKeep compatibility")
            );
            assert_eq!(p.prompt_count, 0, "an objective is not a message");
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
                p.first_prompt.as_deref(),
                Some("Repair login\nKeep compatibility"),
                "internal context, delegated tasks, edits and clears do not replace the objective"
            );
            assert_eq!(
                p.prompt_count, 0,
                "internal context and delegated tasks are not user prompts"
            );
        }
    }

    #[test]
    fn previews_prefer_genuine_user_text_over_goal_objectives_in_either_order() {
        for goal_first in [true, false] {
            let (_dir, persistence) = fixture();
            let mut log = ThreadLog::create(&persistence).expect("create");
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
                assert_eq!(p.first_prompt.as_deref(), Some("Focus on the timeout"));
                assert_eq!(p.prompt_count, 2);
            }
        }
    }

    /// A file whose stem is not a session id is not a session: the store can
    /// never be asked about it again (the grammar rejects the id at every
    /// lookup), so a row for it would be a directory entry nothing resolves.
    #[test]
    fn enumeration_skips_a_stem_that_is_not_a_session_id() {
        let (_dir, persistence) = fixture();
        let mut log = ThreadLog::create(&persistence).expect("create");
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

        assert!(persistence.session_metadata(&session_id).unwrap().is_none());
        persistence.migrate_jsonl(&session_id).unwrap();
        let metadata = persistence
            .session_metadata(&session_id)
            .expect("the stat succeeded")
            .expect("the log is there");
        assert_eq!(metadata.session_id, session_id);

        assert!(
            persistence
                .session_metadata(&uuid::Uuid::now_v7().to_string())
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

    /// The default pick passes over an archived session, and archiving is not
    /// closing: the row still lists, and only the pick filters. Bare `aj connect` already reads its peer's rows this way, and
    /// this is the local analogue.
    #[test]
    fn the_default_pick_passes_over_an_archived_session() {
        let (_dir, persistence) = fixture();
        let (older, _) = legacy_session(&persistence, "older", "hi");

        persistence.migrate_jsonl(&older).unwrap();
        let newer = &crate::sqlite::migration_uuid(Some(Utc::now() + chrono::Duration::days(1)))
            .to_string();
        stored_session(&persistence, newer);
        assert_eq!(
            persistence.get_latest_session_id().expect("pick"),
            Some(newer.to_string()),
            "the younger session is the default pick",
        );

        persistence.write_archived(newer, true).unwrap();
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

        persistence.write_archived(&older, true).unwrap();
        assert_eq!(
            persistence.get_latest_session_id().expect("pick"),
            None,
            "with every session put away the pick is empty, as against an empty store",
        );
    }

    #[test]
    fn listing_does_not_parse_session_contents() {
        let (_dir, persistence) = fixture();
        let mut log = ThreadLog::create(&persistence).expect("create");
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
            vec![session_id],
            "only the stored session is listed",
        );
    }

    #[test]
    fn switcher_reads_metadata_and_prompts_from_one_snapshot() {
        let (_dir, persistence) = fixture();
        let log = std::cell::RefCell::new(ThreadLog::create(&persistence).unwrap());
        append_user_then_assistant(&mut log.borrow_mut(), "first", "ok");
        let session = log.borrow().session_id().to_owned();
        let polls = std::cell::Cell::new(0);
        let (rows, previews) = persistence
            .thread_listing(&[], &|| {
                // The first poll precedes the read. Commit from another
                // connection as soon as the directory is available.
                polls.set(polls.get() + 1);
                if polls.get() == 2 {
                    append_user_then_assistant(&mut log.borrow_mut(), "second", "ok");
                    persistence.write_tag(&session, Some("updated")).unwrap();
                    persistence.write_archived(&session, true).unwrap();
                }
                false
            })
            .unwrap();
        assert_eq!(rows[0].1.tag, None);
        assert!(!rows[0].1.archived);
        assert_eq!(previews[0].prompt_count, 1);
        let (rows, previews) = persistence.thread_listing(&[], &|| false).unwrap();
        assert_eq!(rows[0].1.tag.as_deref(), Some("updated"));
        assert!(rows[0].1.archived);
        assert_eq!(previews[0].prompt_count, 2);
    }

    #[test]
    fn thread_preview_ignores_non_user_first_messages() {
        let (_dir, persistence) = fixture();
        let mut log = ThreadLog::create(&persistence).expect("create");
        // First message is a tool_result (not a user prompt). The
        // preview should leave `first_prompt` at `None`.
        log.append(
            AgentId::Main,
            message_entry(AgentMessage::wire(Message::ToolResult(
                ToolResultMessage::text("x", "ping", "ok", false),
            ))),
        )
        .expect("append");

        let p = preview_of(&persistence, log.session_id());
        assert!(p.first_prompt.is_none());
        assert_eq!(p.prompt_count, 0);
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
    fn thread_preview_populates_created_at_from_session_id() {
        let (_dir, persistence) = fixture();
        let mut log = ThreadLog::create(&persistence).expect("create");
        append_user_then_assistant(&mut log, "hi", "ok");
        let session_id = log.session_id().to_string();

        let p = preview_of(&persistence, &session_id);
        let expected =
            super::parse_session_id_created_at(&session_id).expect("freshly-minted id parses");
        assert_eq!(p.created_at, expected);
    }

    #[test]
    fn thread_preview_excludes_assistant_and_tool_result_entries() {
        let (_dir, persistence) = fixture();
        let mut log = ThreadLog::create(&persistence).expect("create");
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
        assert_eq!(preview_of(&persistence, log.session_id()).prompt_count, 1);
    }
}
