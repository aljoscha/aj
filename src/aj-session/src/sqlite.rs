//! Project-scoped, append-only session entries in a shared database.
//!
//! A session's entries are filed under threads: the main thread,
//! each branch of it and each sub-agent run is one line of rows with
//! its own id and a pointer to the thread and entry it continues
//! from. The first thread also holds the session's meta entries, the
//! system prompt first. Every row keeps its whole entry and its
//! session-wide seq, so reading a session in append order
//! returns exactly what was written.
//!
//! A branch is read by thread: [`SqliteStore::entries`] reads a
//! stretch of one, and [`SqliteStore::walk`] visits stretches of several
//! in append order without reading them. Neither passes over a row of a
//! thread it was not asked for. Reading a whole session in append
//! order is for the readers that want all of it.
//!
//! The store decides where an entry belongs. A writer hands over the entry,
//! which names the agent it is for and the entry it continues from, and the
//! append's transaction files it (see [`place`]), assigns its seq and
//! answers where it landed. An import files a whole session by the same rule.
//!
//! One host writes a session at a time, which the session lock enforces. The
//! store does not acquire that lock, repair history, or decide when a session
//! becomes durable. Callers own those policies.
//!
//! A write that finds the database locked by another connection for longer
//! than the busy timeout fails with an error [`SqliteError::is_busy`]
//! recognizes. It has changed nothing and can be tried again.

mod timeline;
use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;
pub(crate) use timeline::Timeline;

use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use thiserror::Error;

use crate::log::{LogEntry, ThreadKind};
use aj_agent::events::AgentId;

use crate::threads::{self, Class};

/// How long a statement waits for another connection's lock unless its
/// store is told otherwise (see [`SqliteStore::set_busy_timeout`]).
pub(crate) const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
/// Largest write-ahead log left on disk after a checkpoint, in bytes.
const WAL_SIZE_LIMIT: i64 = 64 * 1024 * 1024;

/// `('a', 'b')`: row types as an SQL list.
fn sql_list(types: &[&[&str]]) -> String {
    let quoted: Vec<String> = types
        .iter()
        .flat_map(|types| types.iter())
        .map(|kind| format!("'{kind}'"))
        .collect();
    format!("({})", quoted.join(", "))
}

/// Row types of messages the agents exchange.
static MESSAGES: LazyLock<String> =
    LazyLock::new(|| sql_list(&[threads::MESSAGE_TYPES, threads::TOOL_OUTPUT_TYPES]));

/// Selects the state entries: `type IN (...)` over
/// [`threads::STATE_TYPES`]. The list decides which rows a query returns.
/// The `entries_state` index only makes that fast, and only while its
/// frozen list is this one: a query with another list reads the same
/// rows through `entries_path`.
static STATE: LazyLock<String> =
    LazyLock::new(|| format!("type IN {}", sql_list(&[threads::STATE_TYPES])));

// A cursor identifies a sequence within one Main and its sub-agents.
// Recurse for legacy nested runs, never into another Main.
fn point_query(column: &str) -> String {
    format!("WITH RECURSIVE owned(id) AS (
        SELECT ?1 UNION ALL SELECT t.id FROM threads t JOIN owned o ON t.parent=o.id WHERE t.kind='sub'
    ) SELECT {column} FROM entries WHERE thread IN owned AND seq=?2")
}

/// The next row of a span for [`SqliteStore::walk`]: seq and type,
/// read from `entries_path` alone, in the index's own order.
fn walk_sql(descending: bool) -> String {
    let order = if descending { "DESC" } else { "ASC" };
    format!(
        "SELECT seq, type FROM entries INDEXED BY entries_path
         WHERE thread = ?1 AND seq > ?2 AND seq <= ?3
           AND (?4 IS NULL OR type = ?4)
         ORDER BY seq {order} LIMIT 1"
    )
}

/// The entries of a span for [`SqliteStore::entries`], all of them or the
/// state entries. The state query names no index: the planner takes
/// `entries_state` while its list is this build's, and `entries_path`
/// otherwise.
fn entries_sql(state: bool) -> String {
    if state {
        format!(
            "SELECT seq, entry FROM entries
             WHERE thread = ?1 AND seq > ?2 AND seq <= ?3 AND {}
             ORDER BY seq",
            *STATE
        )
    } else {
        "SELECT seq, entry FROM entries INDEXED BY entries_path
         WHERE thread = ?1 AND seq > ?2 AND seq <= ?3 ORDER BY seq"
            .to_owned()
    }
}

/// What each model response of a span reported, for
/// [`SqliteStore::usage`]. The two expressions are the keys of
/// `entries_usage`, written as the index writes them, so the index
/// answers the query and no entry is read.
const USAGE_SQL: &str = "SELECT seq, json_extract(entry, '$.message.usage'),
            json_extract(entry, '$.message.stop_reason')
     FROM entries INDEXED BY entries_usage
     WHERE thread = ?1 AND seq > ?2 AND seq <= ?3 AND type = 'assistant'
     ORDER BY seq";

/// Recovery candidates, including a run whose turn ended before its report committed.
const SUB_THREADS_WITH_WORK_SQL: &str = "SELECT th.id, th.turn = 'working' FROM threads th
             INDEXED BY threads_session
             WHERE th.session = ?1 AND th.kind = 'sub' AND (
                 th.turn <> 'idle'
                 OR EXISTS (SELECT 1 FROM tasks t
                            WHERE t.thread = th.id)
                 OR EXISTS (SELECT 1 FROM pending p
                            WHERE p.thread = th.id))
             ORDER BY th.ordinal";

/// Applied in order, each at most once, and counted in `PRAGMA
/// user_version`. A released migration is never edited or reordered, not
/// even in its whitespace: a schema change is a new one at the end. Each is
/// a literal, so nothing a later build changes elsewhere can alter it, and
/// a test pins the fingerprint of every released prefix.
const MIGRATIONS: &[(&str, &str)] = &[
    ("001-initial", INITIAL_001),
    (
        "002-run-end-index",
        "CREATE INDEX entries_run_end ON entries(thread) WHERE type = 'sub_agent_end';",
    ),
    ("003-entry-text", ENTRY_TEXT_003),
    ("004-branch-annotations", BRANCH_ANNOTATIONS_004),
    ("005-thread-tags", THREAD_TAGS_005),
    ("006-deletion", DELETION_006),
    ("007-thread-pending", THREAD_PENDING_007),
    ("008-thread-tasks", THREAD_TASKS_008),
    ("009-thread-entries", include_str!("sqlite/009.sql")),
    ("010-local-sequences", include_str!("sqlite/010.sql")),
    ("011-legacy-imports", include_str!("sqlite/011.sql")),
    ("012-thread-uuid", include_str!("sqlite/012.sql")),
    ("013-session-uuid", include_str!("sqlite/013.sql")),
];

// Only running commands still have records. Seed every existing Main
// from the old counter to cover completed tasks and allocation-only IDs.
const THREAD_TASKS_008: &str = r#"
ALTER TABLE threads ADD COLUMN last_task INTEGER NOT NULL DEFAULT 0
    CHECK (last_task >= 0 AND (kind = 'main' OR last_task = 0));
UPDATE threads SET last_task = (SELECT last_task FROM sessions WHERE id = threads.session)
WHERE kind = 'main';
ALTER TABLE sessions DROP COLUMN last_task;

CREATE TABLE thread_tasks (
    thread INTEGER NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    id INTEGER NOT NULL CHECK (id > 0),
    call_id TEXT NOT NULL,
    command TEXT NOT NULL,
    pid INTEGER NOT NULL CHECK (pid > 1),
    process_start INTEGER NOT NULL,
    output_path TEXT NOT NULL,
    exit_path TEXT NOT NULL,
    started_at TEXT NOT NULL,
    PRIMARY KEY (thread, id)
) STRICT;
INSERT INTO thread_tasks
    SELECT thread, id, call_id, command, pid, process_start, output_path, exit_path, started_at
    FROM tasks;
DROP TABLE tasks;
ALTER TABLE thread_tasks RENAME TO tasks;
"#;

// Preserve queue order, including edits that kept their original place.
const THREAD_PENDING_007: &str = r#"
CREATE TABLE thread_pending (
    thread INTEGER NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    id TEXT NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('steering', 'follow_up', 'task_notification')),
    body TEXT NOT NULL,
    PRIMARY KEY (thread, id)
) STRICT;
INSERT INTO thread_pending(rowid, thread, id, kind, body)
    SELECT rowid, thread, id, kind, body FROM pending;
DROP TABLE pending;
ALTER TABLE thread_pending RENAME TO pending;
"#;

// Thread addresses escape the host. SQLite's default allocator would reuse
// the highest deleted rowid, letting a stale address name unrelated work.
const DELETION_006: &str = r#"
ALTER TABLE threads ADD COLUMN history_only INTEGER NOT NULL DEFAULT 0
    CHECK (history_only = 0 OR (history_only = 1 AND kind = 'main'));
CREATE INDEX threads_parent ON threads(parent);
CREATE TABLE retired_ids (highest INTEGER NOT NULL, session INTEGER NOT NULL) STRICT;
INSERT INTO retired_ids VALUES (0, 0);
CREATE VIEW next_session AS
    SELECT MAX(session, COALESCE((SELECT MAX(id) FROM sessions), 0)) + 1 AS id
    FROM retired_ids;
CREATE VIEW next_thread AS
    SELECT MAX(highest, COALESCE((SELECT MAX(id) FROM threads), 0)) + 1 AS id
    FROM retired_ids;
"#;

const THREAD_TAGS_005: &str = r#"
INSERT INTO threads (session, kind, last_seq)
SELECT id, 'main', 0 FROM sessions s
WHERE label IS NOT NULL AND NOT EXISTS (SELECT 1 FROM threads WHERE session = s.id);
UPDATE threads SET label = COALESCE((SELECT label FROM sessions WHERE id = threads.session), label)
WHERE id = (SELECT root.id FROM threads root WHERE root.session = threads.session ORDER BY (root.kind = 'main') DESC, root.id LIMIT 1);
DROP INDEX sessions_annotated;
ALTER TABLE sessions DROP COLUMN label;
"#;

const BRANCH_ANNOTATIONS_004: &str = r#"
ALTER TABLE threads ADD COLUMN label TEXT
    CHECK (label IS NULL OR length(CAST(label AS BLOB)) BETWEEN 1 AND 80);
ALTER TABLE threads ADD COLUMN archived INTEGER NOT NULL DEFAULT 0
    CHECK (archived IN (0, 1));
CREATE INDEX entries_directory ON entries(
    session, seq, entry_id, CASE WHEN json_valid(entry) THEN json_extract(entry, '$.timestamp') END
);
"#;

/// A full-text index over what users and assistants said: the text blocks
/// of each `user` and `assistant` entry, joined by a blank line, in one row
/// keyed by the entry's `(session, seq)`. An entry without a text block has
/// no row. Reasoning, tool calls and tool output are not indexed: they are
/// most of a session's bytes and little of what is searched for.
///
/// The store never reads the index. Its readers are tools that open the
/// database themselves and run `entry_text MATCH ...`, joining `entries` on
/// `(session, seq)`. The table and its three columns are their contract.
///
/// Triggers maintain it, so no write path can leave it behind: an entry is
/// indexed in the transaction that inserts it, and a session's rows go with
/// the session. Entries are never updated or deleted on their own, and
/// nothing maintains the index for such a write. The triggers read only
/// blocks that are JSON objects, so no entry is refused over its content.
const ENTRY_TEXT_003: &str = r#"
CREATE VIRTUAL TABLE entry_text USING fts5(
    text, session UNINDEXED, seq UNINDEXED, tokenize = 'porter unicode61'
);
INSERT INTO entry_text(text, session, seq)
    SELECT group_concat(
               CASE WHEN block.type = 'object' THEN json_extract(block.value, '$.text') END,
               char(10) || char(10) ORDER BY block.id),
           e.session, e.seq
    FROM entries e, json_each(e.entry, '$.message.content') block
    WHERE e.type IN ('user', 'assistant')
      AND CASE WHEN block.type = 'object' THEN json_extract(block.value, '$.type') END = 'text'
    GROUP BY e.session, e.seq;
CREATE TRIGGER entry_text_insert AFTER INSERT ON entries
WHEN new.type IN ('user', 'assistant') BEGIN
    INSERT INTO entry_text(text, session, seq)
    SELECT group_concat(
               CASE WHEN block.type = 'object' THEN json_extract(block.value, '$.text') END,
               char(10) || char(10) ORDER BY block.id),
           new.session, new.seq
    FROM json_each(new.entry, '$.message.content') block
    WHERE CASE WHEN block.type = 'object' THEN json_extract(block.value, '$.type') END = 'text'
    HAVING count(*) > 0;
END;
CREATE TRIGGER entry_text_delete BEFORE DELETE ON sessions BEGIN
    DELETE FROM entry_text WHERE session = old.id;
END;
"#;

/// `sessions.name` is the session id users see. Activity is derived
/// from thread publications (see `session_activity`).
///
/// A thread's id is assigned by SQLite, so within a session id order is the
/// order threads started. `parent` and `forked_at` name the fork point, the
/// entry a thread continues from (a branch) or was spawned at (a sub-agent
/// run): its thread and its `seq`. `last_seq` is the `seq` of the thread's
/// last entry, not counting the meta entries filed beside it (see
/// [`threads::ends_thread`]). A thread may hold no entry: it is created with
/// the first input accepted for it (see [`Write::fork`]), and
/// the entry that input becomes follows. An empty thread has `last_seq` zero. `turn` is the
/// stored state of the thread's turn.
///
/// Every append maintains the primary key, entry-id and path indexes.
/// The state, usage and run-end indexes hold only their respective entry kinds:
///
/// - `(thread, seq)` addresses an entry within the Main's sequence
/// - `(thread, entry_id)` finds an entry on its owning thread
/// - `entries_path` reads one thread over a range of positions, which is
///   how a branch is read: its thread, then the one it continues from up
///   to the fork point, and so on. It carries the row type, so choosing
///   entries reads none of them.
/// - `entries_run_end` finds a run's completion without reading its messages.
/// - `entries_state` holds the state entries of each thread alone, so the
///   ones before a reader's window are found without passing over the
///   entries between them. Its list of types is frozen here. A type a
///   later build adds is not in it, and a query that asks for that type
///   too is answered from `entries_path` (see [`STATE`]).
/// - `entries_usage` holds, for each model response, the usage it
///   reported and why it stopped, read out of the entry. A reader sums
///   the usage before its window from it. The usage is stored nowhere
///   else outside the entry. A build that reads other fields is answered
///   from the entries (see [`USAGE_SQL`]).
///
/// Deleting a session row deletes everything filed under it, the rows of
/// the full-text index included (see [`ENTRY_TEXT_003`]).
///
/// A pending row belongs to the thread of the agent it is for. Its key is
/// the id of the entry it becomes, which like every entry id is unique
/// within its session and not beyond.
///
/// `tasks` holds the task records of the running commands that outlive
/// the process (see [`TaskRow`]). A row is deleted when its task ends, in
/// the transaction that saves the task notification. The Main thread
/// allocates task IDs for itself and its sub-agents (see [`THREAD_TASKS_008`]).
const INITIAL_001: &str = r#"
CREATE TABLE sessions (
    id INTEGER PRIMARY KEY,
    project TEXT NOT NULL CHECK (project <> ''),
    name TEXT NOT NULL,
    label TEXT CHECK (label IS NULL OR length(CAST(label AS BLOB)) BETWEEN 1 AND 80),
    archived INTEGER NOT NULL DEFAULT 0 CHECK (archived IN (0, 1)),
    last_seq INTEGER NOT NULL DEFAULT 0 CHECK (last_seq >= 0),
    last_task INTEGER NOT NULL DEFAULT 0 CHECK (last_task >= 0),
    updated_at TEXT NOT NULL,
    UNIQUE (project, name)
) STRICT;
-- Listing the labelled and archived sessions reads only those rows.
CREATE INDEX sessions_annotated ON sessions(project, name)
    WHERE label IS NOT NULL OR archived;
CREATE TABLE threads (
    id INTEGER PRIMARY KEY,
    session INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    kind TEXT NOT NULL CHECK (kind IN ('main', 'sub')),
    agent INTEGER CHECK ((kind = 'sub') = (agent IS NOT NULL)),
    parent INTEGER REFERENCES threads(id) ON DELETE CASCADE,
    forked_at INTEGER CHECK ((parent IS NULL) = (forked_at IS NULL)),
    last_seq INTEGER NOT NULL,
    turn TEXT NOT NULL DEFAULT 'idle' CHECK (turn IN ('idle', 'working', 'stopped'))
) STRICT;
CREATE INDEX threads_session ON threads(session);
CREATE TABLE entries (
    session INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    seq INTEGER NOT NULL CHECK (seq > 0),
    thread INTEGER NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    entry_id TEXT NOT NULL,
    type TEXT NOT NULL,
    entry TEXT NOT NULL,
    PRIMARY KEY (session, seq),
    UNIQUE (session, entry_id)
) STRICT;
CREATE INDEX entries_path ON entries(thread, seq, type);
CREATE INDEX entries_usage ON entries(
    thread, seq,
    json_extract(entry, '$.message.usage'),
    json_extract(entry, '$.message.stop_reason')
) WHERE type = 'assistant';
CREATE INDEX entries_state ON entries(thread, seq)
    WHERE type IN ('system_prompt', 'context', 'model_change', 'oracle_model_change', 'oracle_thinking_change', 'oracle_speed_change', 'oracle_verbosity_change', 'account_change', 'thinking_change', 'speed_change', 'verbosity_change', 'env_change', 'goal_change', 'code_mode_store', 'sub_agent_spawn', 'sub_agent_end', 'compaction_failed', 'compaction');
CREATE TABLE pending (
    session INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    id TEXT NOT NULL,
    thread INTEGER NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    kind TEXT NOT NULL CHECK (kind IN ('steering', 'follow_up', 'task_notification')),
    body TEXT NOT NULL,
    PRIMARY KEY (session, id)
) STRICT;
CREATE TABLE tasks (
    session INTEGER NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    id INTEGER NOT NULL CHECK (id > 0),
    thread INTEGER NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    call_id TEXT NOT NULL,
    command TEXT NOT NULL,
    pid INTEGER NOT NULL CHECK (pid > 1),
    process_start INTEGER NOT NULL,
    output_path TEXT NOT NULL,
    exit_path TEXT NOT NULL,
    started_at TEXT NOT NULL,
    PRIMARY KEY (session, id)
) STRICT;
"#;

/// The id SQLite assigned a stored thread.
pub(crate) use crate::ThreadId;

/// One stored thread, as [`SqliteStore::threads`] reads it.
pub(crate) struct ThreadRow {
    pub tag: Option<String>,
    pub archived: bool,
    pub history_only: bool,
    pub id: ThreadId,
    pub owner: AgentId,
    /// The entry it continues from: its thread and position.
    pub parent: Option<(ThreadId, u64)>,
    /// Position and entry id of its last entry.
    pub last_seq: u64,
    pub last_entry_id: String,
}

/// Where the store put an appended entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Landed {
    /// The position the store assigned.
    pub seq: u64,
    /// The turn state the entry left its thread in, when it changed it
    /// (see [`crate::turn::after`]).
    pub turn: Option<crate::TurnState>,
}

/// One write of a live session: a transaction its writer fills with
/// explicit calls and then commits (see [`SqliteStore::begin`]). The
/// writer names every thread it writes to and creates the ones it needs.
/// The store derives none. A write that is dropped changes nothing.
pub(crate) struct Write<'a> {
    timeline: Timeline,
    changes: std::cell::RefCell<timeline::Changes>,
    tx: rusqlite::Transaction<'a>,
    session: i64,
    /// The session as the transaction found it, moved by each append.
    metadata: SessionMetadata,
    updated_at: DateTime<Utc>,
    appended: bool,
    initial_tag: Option<String>,
}

/// A stretch of one thread: its entries at the positions
/// after `after`, up to and including `upto`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Span {
    pub thread: ThreadId,
    pub after: u64,
    pub upto: u64,
}

/// What [`SqliteStore::walk`] reports of one entry without reading it.
pub(crate) struct Shape<'a> {
    pub seq: u64,
    pub thread: ThreadId,
    /// The row type: what kind of message it is, or the entry's own type
    /// for a state entry.
    pub kind: &'a str,
}

impl Shape<'_> {
    pub(crate) fn class(&self) -> Class {
        Class::of_type(self.kind)
    }
}

/// Where a stored entry sits, as [`SqliteStore::locate`] reads it.
pub(crate) struct Located {
    pub seq: u64,
    pub thread: ThreadId,
    pub parent_id: Option<String>,
    /// The row type: what kind of message it is, or the entry's own type
    /// for a state entry.
    pub kind: String,
    /// Whether it is a meta entry, filed beside its thread's own.
    pub meta: bool,
}

/// Something accepted that its agent has not yet taken: an input or a
/// finished task's notification. `id` is the id of the entry it becomes.
/// Appending an entry with that id removes the row in the same
/// transaction, so delivery is neither lost nor repeated.
/// A row belongs to the thread of the agent it is for (see
/// [`owner_thread`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PendingRow {
    pub id: String,
    /// `steering`, `follow_up` or `task_notification`.
    pub kind: String,
    /// An input's content (see [`crate::pending`] for its two forms), or
    /// the task notification's serialized message.
    pub body: String,
}

/// A background task: a running command that does not end with the
/// process that started it. The row is what a later process finds the
/// command by, and it exists exactly while nothing durable says how the
/// command ended. It belongs to the thread of the agent that started
/// the command, as a pending row does, and the task notification is saved there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TaskRow {
    /// The task id users see, unique within the owning Main and its sub-agents.
    pub id: u64,
    /// The tool call that launched the command.
    pub call_id: String,
    pub command: String,
    /// The process that runs the command, which leads its process group.
    pub pid: u32,
    /// When that process started, on the system's own clock. A process
    /// with this pid and another start time is not the task.
    pub process_start: u64,
    /// The file the command's output is written to.
    pub output_path: String,
    /// The file the command's exit status is written to when it ends.
    pub exit_path: String,
    pub started_at: DateTime<Utc>,
}

/// Session-scoped display state, independent of branch selection and history.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SessionAnnotations {
    /// Original root thread tag, projected for session-level callers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    pub archived: bool,
}

/// What a listing shows of a session's messages, read without their bodies.
pub(crate) struct MessageSummary {
    pub count: usize,
    pub last_at: Option<DateTime<Utc>>,
}

/// Storage failures are distinct from validation failures of a session's entries.
#[derive(Debug, Error)]
pub enum SqliteError {
    #[error("SQLite error: {0}")]
    Sql(#[from] rusqlite::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error(
        "the session database has format {0}, which this build cannot read. \
         Use the build that wrote it, or move the database and its `-wal` and `-shm` \
         files aside to start a new one"
    )]
    Version(i64),
    #[error(
        "the session database was written by a build whose storage format differs \
         from this one's. Use that build, or move the database and its `-wal` and \
         `-shm` files aside to start a new one"
    )]
    Format,
    #[error(
        "{0} is left over from a session database that is no longer there. \
         Restore that database, or move the file aside to start a new one"
    )]
    Leftover(std::path::PathBuf),
    #[error("invalid session storage data: {0}")]
    Invalid(String),
    #[error("{0:?} is not a session id")]
    InvalidSessionId(String),
    #[error("session {0:?} already exists")]
    SessionExists(String),
    #[error("session {0:?} does not exist")]
    SessionNotFound(String),
    #[error("entry {entry_id:?} already exists in session {session_id:?}")]
    EntryExists {
        session_id: String,
        entry_id: String,
    },
    /// A run gets one end record, from whoever ends it.
    #[error("the run of thread {thread} already has its end record")]
    RunEnded { thread: ThreadId },
    #[error("session database was opened read-only")]
    ReadOnly,
    /// An invariant was broken: an agent's work has a thread from
    /// the first input accepted for it.
    #[error("{0} has no thread to hold its work")]
    NoThread(String),
}

impl SqliteError {
    /// Another connection held the database past the busy timeout, or a
    /// lock inside it was contended. Nothing of the refused statement or
    /// transaction was applied, so it can be tried again. This is the one
    /// test for "busy" every caller uses.
    pub(crate) fn is_busy(&self) -> bool {
        use rusqlite::ErrorCode::{DatabaseBusy, DatabaseLocked};
        matches!(
            self,
            Self::Sql(rusqlite::Error::SqliteFailure(error, _))
                if matches!(error.code, DatabaseBusy | DatabaseLocked)
        )
    }
}

/// Metadata updated in the same transaction as the entries it describes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionMetadata {
    pub id: String,
    /// Sum of Main clocks. Not a stored position or an entry count.
    pub last_seq: u64,
    /// Most recent thread activity, falling back to session creation time.
    pub updated_at: DateTime<Utc>,
}

/// One SQLite connection bound to an immutable project scope.
///
/// Mutations are atomic and never replace existing entries. One host
/// writes a session at a time: the caller holds the session lock across
/// its read and append lifecycle, and the store relies on it. SQLite
/// serializes transactions across sessions, and a statement waits for
/// another connection's lock up to the busy timeout, five seconds unless
/// [`Self::set_busy_timeout`] says otherwise.
pub struct SqliteStore {
    pub(crate) timeline: Timeline,
    connection: Connection,
    project_id: String,
    read_only: bool,
}

impl SqliteStore {
    /// A store in memory, for running a write's constraints without creating
    /// persistent storage.
    pub(crate) fn in_memory(project_id: &str) -> Result<Self, SqliteError> {
        validate_project_id(project_id)?;
        let mut connection = Connection::open_in_memory()?;
        migrate(&mut connection)?;
        configure(&connection)?;
        Ok(Self {
            connection,
            project_id: project_id.into(),
            timeline: Timeline::default(),
            read_only: false,
        })
    }

    /// Open or create a database bound to a nonempty project identity, and
    /// apply any migration it lacks. Creates parent directories and uses WAL,
    /// NORMAL synchronous writes and foreign keys.
    pub fn open_project(database_path: &Path, project_id: &str) -> Result<Self, SqliteError> {
        validate_project_id(project_id)?;
        let directory = database_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(directory)?;
        match std::fs::metadata(database_path) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                refuse_leftovers(database_path)?;
                install_database(directory, database_path)?;
            }
            Err(error) => return Err(error.into()),
        }
        let mut connection =
            Connection::open_with_flags(database_path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        // Even the schema read can race another connection's WAL checkpoint.
        connection.busy_timeout(BUSY_TIMEOUT)?;
        if !pending_migrations(&connection)?.is_empty() {
            migrate(&mut connection)?;
        }
        configure(&connection)?;
        // A no-op on a database this code created. It switches one that
        // began as an empty file someone else left at the path.
        let mode: String = connection.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(SqliteError::Invalid(format!(
                "expected WAL journal mode, got {mode}"
            )));
        }
        Ok(Self {
            connection,
            project_id: project_id.to_owned(),
            timeline: Timeline::default(),
            read_only: false,
        })
    }

    /// Open an existing database bound to a nonempty project identity, for
    /// reading. Creates no database or directory. SQLite may need WAL
    /// sidecars. A database that lacks a migration is migrated first, which
    /// writes: a reader may be the first process to meet it after an upgrade.
    pub fn open_project_read_only(
        database_path: &Path,
        project_id: &str,
    ) -> Result<Self, SqliteError> {
        validate_project_id(project_id)?;
        let open = || -> Result<Connection, SqliteError> {
            let connection =
                Connection::open_with_flags(database_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            connection.busy_timeout(BUSY_TIMEOUT)?;
            Ok(connection)
        };
        let mut connection = open()?;
        if !pending_migrations(&connection)?.is_empty() {
            drop(connection);
            let mut writer =
                Connection::open_with_flags(database_path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
            writer.busy_timeout(BUSY_TIMEOUT)?;
            migrate(&mut writer)?;
            drop(writer);
            connection = open()?;
        }
        configure(&connection)?;
        Ok(Self {
            connection,
            project_id: project_id.to_owned(),
            timeline: Timeline::default(),
            read_only: true,
        })
    }

    /// Capture annotations, topology and entries in one SQLite read snapshot.
    pub(crate) fn export_interchange(
        &self,
        id: &str,
    ) -> Result<crate::jsonl::Interchange, SqliteError> {
        use crate::jsonl::{ExportId, ExportThread, Header, Interchange, OwnedEntry};
        let _snapshot = self.connection.unchecked_transaction()?;
        let session = self
            .session(id)?
            .ok_or_else(|| SqliteError::SessionNotFound(id.into()))?;
        let annotations = self.connection.query_row(
            "SELECT NULL, archived FROM sessions WHERE id = ?1",
            [session],
            |r| {
                Ok(SessionAnnotations {
                    tag: r.get(0)?,
                    archived: r.get(1)?,
                })
            },
        )?;
        let mut threads = Vec::new();
        let rows = self.threads(id)?;
        for row in rows {
            let (kind, agent) = thread_kind(row.owner);
            threads.push(ExportThread {
                id: ExportId::Thread(row.id),
                kind: kind.into(),
                agent,
                parent: row
                    .parent
                    .map(|(parent, at)| (ExportId::Thread(parent), at)),
                tag: row.tag,
                archived: row.archived,
                history_only: row.history_only,
            });
        }
        // The snapshot's cursors can have gaps. Only fork points need
        // translating to dense, one-based file positions.
        let mut positions: std::collections::HashMap<_, _> = threads
            .iter()
            .filter_map(|thread| thread.parent.map(|(_, at)| (at, None)))
            .collect();
        let mut entries = Vec::new();
        let mut ordered = self.ordered_entries(session)?;
        self.timeline.order_for_export(&mut ordered)?;
        for (cursor, thread, entry) in ordered {
            entries.push(OwnedEntry {
                thread: ExportId::Thread(thread),
                entry,
            });
            if let Some(position) = positions.get_mut(&cursor) {
                *position = Some(u64::try_from(entries.len()).expect("entry count fits u64"));
            }
        }
        for thread in &mut threads {
            if let Some((_, at)) = &mut thread.parent {
                *at = positions[at]
                    .ok_or_else(|| SqliteError::Invalid("missing fork point".into()))?;
            }
        }
        Ok(Interchange {
            header: Header {
                format: "aj-session".into(),
                version: 3,
                session: Some(id.to_owned()),
                entry_count: entries.len(),
                annotations,
                threads,
            },
            entries,
        })
    }

    /// Dry runs must not upgrade a database just to check the migration record.
    /// Before schema 011, a session of the same name was the only record.
    pub(crate) fn migration_seen(
        path: &Path,
        project: &str,
        source: &str,
    ) -> Result<bool, SqliteError> {
        validate_project_id(project)?;
        validate_session_id(source)?;
        if !path.try_exists()? {
            return Ok(false);
        }
        let mut db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        db.busy_timeout(BUSY_TIMEOUT)?;
        let tx = db.transaction()?;
        let applied = MIGRATIONS.len() - pending_migrations(&tx)?.len();
        if applied == 0 {
            return Ok(false);
        }
        if applied >= 11
            && tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM legacy_imports WHERE project=?1 AND original_id=?2)",
                params![project, source],
                |row| row.get::<_, bool>(0),
            )?
        {
            return Ok(true);
        }
        Ok(session_row(&tx, project, source)?.is_some())
    }

    fn begin_import(
        &mut self,
        id: &str,
        archived: bool,
        updated_at: DateTime<Utc>,
        legacy_source: Option<&str>,
    ) -> Result<rusqlite::Transaction<'_>, SqliteError> {
        validate_session_id(id)?;
        self.ensure_writable()?;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if session_row(&tx, &self.project_id, id)?.is_some() {
            return Err(SqliteError::SessionExists(id.into()));
        }
        if let Some(source) = legacy_source {
            tx.execute(
                "INSERT INTO legacy_imports(project,original_id) VALUES (?1,?2)",
                params![self.project_id, source],
            )?;
        }
        tx.execute(
            "INSERT INTO sessions (id, project, name, archived, created_at)
             VALUES ((SELECT id FROM next_session), ?1, ?2, ?3, ?4)",
            params![self.project_id, id, archived, timestamp(updated_at)],
        )?;
        Ok(tx)
    }

    /// Import validated owned history without live append's turn and pending effects.
    pub(crate) fn import_interchange(
        &mut self,
        id: &str,
        data: &crate::jsonl::Interchange,
        updated_at: DateTime<Utc>,
        legacy_source: Option<&str>,
    ) -> Result<(), SqliteError> {
        let tx = self.begin_import(
            id,
            data.header.annotations.archived,
            updated_at,
            legacy_source,
        )?;
        let session = tx.last_insert_rowid();
        // A v3 export may not duplicate history anywhere in this store.
        // Check under the same write lock as insertion. The newly inserted
        // session row is not a collision, but a matching sibling project is.
        if data.header.version == 3
            && tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM sessions WHERE name=?1 AND id<>?2)",
                params![id, session],
                |r| r.get::<_, bool>(0),
            )?
        {
            return Err(SqliteError::SessionExists(id.into()));
        }
        let mut remap = std::collections::HashMap::new();
        // Allocate threads in header order, including empty ones. Their
        // parent links are needed for agent clocks. Replace file offsets
        // with the parent entries' own sequences before committing.
        for thread in &data.header.threads {
            let parent = thread.parent.map(|(parent, _)| remap[&parent]);
            let at = thread.parent.map(|(_, at)| integer(at)).transpose()?;
            let new_id = match thread.id {
                crate::jsonl::ExportId::Local(_) => ThreadId::now_v7(),
                crate::jsonl::ExportId::Thread(id) => {
                    if tx.query_row(
                        "SELECT EXISTS(SELECT 1 FROM threads WHERE id=?1)",
                        [id],
                        |r| r.get::<_, bool>(0),
                    )? {
                        return Err(SqliteError::Invalid(format!("thread {id} already exists")));
                    }
                    id
                }
            };
            tx.execute(
                "INSERT INTO threads (id, ordinal, session, kind, agent, parent, forked_at, last_seq, label, archived, history_only)
                 VALUES (?9, (SELECT COALESCE(MAX(ordinal),0)+1 FROM threads WHERE session=?1), ?1, ?2, ?3, ?4, ?5, 0, ?6, ?7, ?8)",
                params![session, thread.kind, thread.agent.map(limit_integer).transpose()?, parent, at, thread.tag, thread.archived, thread.history_only,new_id],
            )?;
            remap.insert(thread.id, new_id);
        }
        let metadata = SessionMetadata {
            id: id.into(),
            last_seq: 0,
            updated_at,
        };
        {
            let mut existing =
                tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM entries WHERE entry_id=?1)")?;
            let mut statement = tx.prepare_cached(INSERT_ENTRY)?;
            for (position, owned) in (1_u64..).zip(&data.entries) {
                let entry = &owned.entry;
                if data.header.version == 3
                    && existing.query_row([&entry.id], |r| r.get::<_, bool>(0))?
                {
                    return Err(SqliteError::Invalid(format!(
                        "entry {} already exists",
                        entry.id
                    )));
                }
                let thread = remap[&owned.thread];
                let seq = advance(&tx, thread, updated_at)?;
                let text = serde_json::to_string(entry)?;
                insert(
                    &mut statement,
                    params![seq, thread, entry.id, row_type(entry)?, text],
                    &metadata,
                    entry,
                )?;
                if threads::ends_thread(entry.thread, position) {
                    tx.execute(
                        "UPDATE threads SET last_seq = ?2 WHERE id = ?1",
                        params![thread, seq],
                    )?;
                }
            }
            let mut anchor = tx.prepare_cached(
                "UPDATE threads SET forked_at = (
                     SELECT seq FROM entries WHERE thread = threads.parent AND entry_id = ?2
                 ) WHERE id = ?1",
            )?;
            for thread in &data.header.threads {
                if let Some((_, at)) = thread.parent {
                    let index = usize::try_from(at - 1).expect("validated file position");
                    anchor.execute(params![remap[&thread.id], data.entries[index].entry.id])?;
                }
            }
        }

        tx.commit()?;
        Ok(())
    }

    /// Atomically import a whole session with its label and archive
    /// marker, or change nothing. The entries are filed by their parent
    /// links (see [`place`]), which is all a legacy file says of its
    /// threads. Every thread starts idle and no pending row is retired.
    ///
    /// A session identity that exists is refused even when its entries
    /// match. Entries keep their serialized fields and order within each
    /// Main and its agents. No normalization or repair occurs.
    pub(crate) fn import_session(
        &mut self,
        session_id: &str,
        entries: &[&LogEntry],
        updated_at: DateTime<Utc>,
        annotations: &SessionAnnotations,
        legacy_source: Option<&str>,
    ) -> Result<(), SqliteError> {
        validate_tag(annotations.tag.as_deref())?;
        let stored = serialize(entries)?;
        let tx = self.begin_import(session_id, annotations.archived, updated_at, legacy_source)?;
        let session = tx.last_insert_rowid();
        import_entries(&tx, session, session_id, entries, &stored, updated_at)?;
        if !entries.is_empty()
            && !tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM threads WHERE session = ?1 AND kind = 'main')",
                [session],
                |row| row.get::<_, bool>(0),
            )?
        {
            return Err(SqliteError::Invalid(
                "session history has no Main thread".into(),
            ));
        }
        if entries.is_empty() && annotations.tag.is_some() {
            tx.execute(
                "INSERT INTO threads (id, ordinal, session, kind, last_seq) VALUES (?2, 1, ?1, 'main', 0)",
                params![session,ThreadId::now_v7()],
            )?;
        }
        tx.execute(
            "UPDATE threads SET label = ?2 WHERE id = (SELECT id FROM threads WHERE session = ?1 AND kind = 'main' ORDER BY ordinal LIMIT 1)",
            params![session, annotations.tag],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Begin a write of a stored session. A session that is not stored
    /// is [`SqliteError::SessionNotFound`].
    pub(crate) fn begin(
        &self,
        session_id: &str,
        updated_at: DateTime<Utc>,
    ) -> Result<Write<'_>, SqliteError> {
        let (tx, session) = self.write(session_id)?;
        self.timeline.load(&tx, session)?;
        let metadata = SessionMetadata {
            id: session_id.to_owned(),
            last_seq: self.timeline.end(session),
            updated_at,
        };
        Ok(Write {
            timeline: self.timeline.clone(),
            changes: Default::default(),
            tx,
            session,
            metadata,
            updated_at,
            appended: false,
            initial_tag: None,
        })
    }

    /// Begin the write that creates a session, with its label and archive
    /// marker. Its first thread is the write's to create (see
    /// [`Write::root`]). A session that exists is
    /// [`SqliteError::SessionExists`].
    pub(crate) fn begin_session(
        &self,
        session_id: &str,
        annotations: &SessionAnnotations,
        updated_at: DateTime<Utc>,
    ) -> Result<Write<'_>, SqliteError> {
        validate_session_id(session_id)?;
        validate_tag(annotations.tag.as_deref())?;
        self.ensure_writable()?;
        let tx =
            rusqlite::Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        if session_row(&tx, &self.project_id, session_id)?.is_some() {
            return Err(SqliteError::SessionExists(session_id.to_owned()));
        }
        tx.execute(
            "INSERT INTO sessions (id, project, name, archived, created_at)
             VALUES ((SELECT id FROM next_session), ?1, ?2, ?3, ?4)",
            params![
                self.project_id,
                session_id,
                annotations.archived,
                timestamp(updated_at)
            ],
        )?;
        let session = tx.last_insert_rowid();
        let metadata = SessionMetadata {
            id: session_id.to_owned(),
            last_seq: 0,
            updated_at,
        };
        self.timeline.load(&tx, session)?;
        Ok(Write {
            timeline: self.timeline.clone(),
            changes: Default::default(),
            tx,
            session,
            metadata,
            updated_at,
            appended: false,
            initial_tag: annotations.tag.clone(),
        })
    }

    /// Whether the session exists, including a session with no entries.
    pub fn contains_session(&self, session_id: &str) -> Result<bool, SqliteError> {
        Ok(self.session(session_id)?.is_some())
    }

    /// Return metadata without decoding any entries. Missing sessions yield None.
    pub fn session_metadata(
        &self,
        session_id: &str,
    ) -> Result<Option<SessionMetadata>, SqliteError> {
        validate_session_id(session_id)?;
        Ok(stored_session(&self.connection, &self.project_id, session_id)?.map(|(_, m)| m))
    }

    /// Every session of this project as a listing shows it, sorted by
    /// session identity. One statement, so each row and the rows together
    /// are one snapshot. No entries are decoded.
    pub fn list_sessions(&self) -> Result<Vec<(SessionMetadata, SessionAnnotations)>, SqliteError> {
        let mut stmt = self.connection.prepare_cached(
            "SELECT id, name, last_seq, updated_at,
                    (SELECT label FROM threads WHERE session = s.id AND kind = 'main' AND NOT history_only ORDER BY ordinal LIMIT 1),
                    archived FROM session_activity s WHERE project = ?1 ORDER BY name",
        )?;
        let rows = stmt.query_map([&self.project_id], |row| {
            let annotations = SessionAnnotations {
                tag: row.get(4)?,
                archived: row.get(5)?,
            };
            Ok((metadata_row(row)?.1, annotations))
        })?;
        let mut sessions = Vec::new();
        for row in rows {
            let (metadata, annotations) = row?;
            validate_tag(annotations.tag.as_deref())?;
            sessions.push((metadata, annotations));
        }
        Ok(sessions)
    }

    /// Explicit cross-project catalog discovery, without reading entries.
    /// Session operations on this handle remain bound to its own project.
    pub fn project_ids(&self) -> Result<Vec<String>, SqliteError> {
        let mut statement = self
            .connection
            .prepare_cached("SELECT DISTINCT project FROM sessions ORDER BY project")?;
        Ok(statement
            .query_map([], |row| row.get(0))?
            .collect::<Result<_, _>>()?)
    }

    /// Read annotations without materializing history. Unset fields use defaults.
    pub fn annotations(&self, session_id: &str) -> Result<SessionAnnotations, SqliteError> {
        validate_session_id(session_id)?;
        let annotations = self
            .connection
            .query_row(
                "SELECT (SELECT label FROM threads WHERE session = sessions.id AND kind = 'main' AND NOT history_only ORDER BY ordinal LIMIT 1),
                        archived FROM sessions WHERE project = ?1 AND name = ?2",
                params![self.project_id, session_id],
                |row| {
                    Ok(SessionAnnotations {
                        tag: row.get(0)?,
                        archived: row.get(1)?,
                    })
                },
            )
            .optional()?
            .unwrap_or_default();
        validate_tag(annotations.tag.as_deref())?;
        Ok(annotations)
    }

    /// Set one normalized label of a stored session, without changing
    /// archiving or the update time. The caller holds the session writer
    /// lock.
    pub fn set_tag(&self, session_id: &str, tag: Option<&str>) -> Result<(), SqliteError> {
        validate_tag(tag)?;
        let (tx, session) = self.write(session_id)?;
        let changed = tx.execute(
            "UPDATE threads SET label = ?2 WHERE id = (SELECT id FROM threads WHERE session = ?1 AND kind = 'main' AND NOT history_only ORDER BY ordinal LIMIT 1)",
            params![session, tag],
        )?;
        if changed == 0 {
            return Err(SqliteError::NoThread(session_id.into()));
        }
        tx.commit()?;
        Ok(())
    }

    /// Set archiving of a stored session, without changing the label or the
    /// update time. The caller holds the session writer lock.
    pub fn set_archived(&self, session_id: &str, archived: bool) -> Result<(), SqliteError> {
        self.annotate(session_id, "archived", &archived)
    }

    fn annotate(
        &self,
        session_id: &str,
        column: &str,
        value: &dyn rusqlite::ToSql,
    ) -> Result<(), SqliteError> {
        validate_session_id(session_id)?;
        self.ensure_writable()?;
        let changed = self.connection.execute(
            &format!("UPDATE sessions SET {column} = ?3 WHERE project = ?1 AND name = ?2"),
            params![self.project_id, session_id, value],
        )?;
        if changed == 0 {
            return Err(SqliteError::SessionNotFound(session_id.to_owned()));
        }
        Ok(())
    }

    pub(crate) fn user_threads(
        &self,
        session_id: &str,
    ) -> Result<Option<Vec<ThreadId>>, SqliteError> {
        let mut stmt = self.connection.prepare_cached(
            "SELECT th.id FROM sessions s
             LEFT JOIN threads th ON th.session = s.id AND th.kind = 'main' AND NOT th.history_only
             WHERE s.project = ?1 AND s.name = ?2 ORDER BY th.ordinal",
        )?;
        let mut rows = stmt.query(params![self.project_id, session_id])?;
        let mut threads: Option<Vec<ThreadId>> = None;
        while let Some(row) = rows.next()? {
            let ids = threads.get_or_insert_default();
            if let Some(id) = row.get::<_, Option<ThreadId>>(0)? {
                ids.push(id);
            }
        }
        Ok(threads)
    }

    /// Main threads only, including named branches without messages. This
    /// reads each tip's timestamp, not the transcript or sibling activity.
    pub(crate) fn branches(
        &self,
        session_id: &str,
    ) -> Result<Vec<crate::ThreadSummary>, SqliteError> {
        validate_session_id(session_id)?;
        Ok(self
            .branch_directory(Some(session_id))?
            .into_iter()
            .map(|(_, branch)| branch)
            .collect())
    }

    pub(crate) fn branch_directory(
        &self,
        session_id: Option<&str>,
    ) -> Result<Vec<(String, crate::ThreadSummary)>, SqliteError> {
        let mut stmt = self.connection.prepare_cached(
            "WITH child_activity AS (
                 SELECT parent, id AS child_id, MAX(last_seq) AS tip, SUM(turn = 'working') > 0 AS working FROM threads
                 WHERE kind = 'sub' AND session IN (SELECT id FROM sessions WHERE project = ?1 AND (?2 IS NULL OR name = ?2)) GROUP BY parent
             )
             SELECT th.id, th.parent, th.forked_at, head.entry_id,
                    th.label, th.archived, MAX(th.last_seq, COALESCE(child.tip, 0)),
                    COALESCE(CASE WHEN json_valid(e.entry) THEN json_extract(e.entry, '$.timestamp') END,
                        (SELECT CASE WHEN json_valid(first.entry) THEN json_extract(first.entry, '$.timestamp') END FROM entries first
                         WHERE first.thread = (SELECT id FROM threads WHERE session=th.session ORDER BY ordinal LIMIT 1) AND first.seq=1),
                        CASE WHEN s.last_seq = 0 THEN s.updated_at
                             ELSE '1970-01-01T00:00:00Z' END),
                    s.name,
                    th.turn = 'working' OR COALESCE(child.working, 0)
             FROM threads th INDEXED BY threads_session
             JOIN session_activity s ON s.id = th.session
             LEFT JOIN child_activity child ON child.parent = th.id
             LEFT JOIN entries head INDEXED BY entries_directory ON head.thread = CASE WHEN th.last_seq = 0 THEN th.parent ELSE th.id END AND head.seq = CASE WHEN th.last_seq = 0 THEN th.forked_at ELSE th.last_seq END
             LEFT JOIN entries e INDEXED BY entries_directory ON e.thread = CASE WHEN child.tip > th.last_seq THEN child.child_id WHEN th.last_seq = 0 THEN th.parent ELSE th.id END
                 AND e.seq = CASE WHEN child.tip > th.last_seq THEN child.tip WHEN th.last_seq=0 THEN th.forked_at ELSE th.last_seq END
             WHERE s.project = ?1 AND (?2 IS NULL OR s.name = ?2) AND th.kind = 'main' AND NOT th.history_only ORDER BY s.name, th.ordinal",
        )?;
        let mut rows = stmt.query(params![self.project_id, session_id])?;
        let mut branches = Vec::new();
        while let Some(row) = rows.next()? {
            let parent = row
                .get::<_, Option<ThreadId>>(1)?
                .map(|parent| unsigned_column(row, 2).map(|at| (parent, at)))
                .transpose()?;
            let tag: Option<String> = row.get(4)?;
            validate_tag(tag.as_deref())?;
            branches.push((
                row.get(8)?,
                crate::ThreadSummary {
                    id: row.get(0)?,
                    parent,
                    head: row.get(3)?,
                    tag,
                    archived: row.get(5)?,
                    last_seq: unsigned_column(row, 6)?,
                    last_activity: time_column(row, 7)?,
                    has_open_turn: row.get(9)?,
                },
            ));
        }
        Ok(branches)
    }

    /// Read one Main thread's metadata, refusing foreign or sub-agent threads.
    pub(crate) fn branch_annotations(
        &self,
        session_id: &str,
        branch: ThreadId,
    ) -> Result<SessionAnnotations, SqliteError> {
        let session = self
            .session(session_id)?
            .ok_or_else(|| SqliteError::SessionNotFound(session_id.into()))?;
        let annotations = self
            .connection
            .query_row(
                "SELECT label, archived FROM threads
             WHERE session = ?1 AND id = ?2 AND kind = 'main' AND NOT history_only",
                params![session, branch],
                |row| {
                    Ok(SessionAnnotations {
                        tag: row.get(0)?,
                        archived: row.get(1)?,
                    })
                },
            )
            .optional()?
            .ok_or_else(|| {
                SqliteError::Invalid(format!("session {session_id:?} has no branch {branch}"))
            })?;
        validate_tag(annotations.tag.as_deref())?;
        Ok(annotations)
    }

    /// Set thread metadata without changing activity. Original Main also
    /// supplies the session display tag.
    pub(crate) fn set_branch_tag(
        &self,
        session: &str,
        branch: ThreadId,
        tag: Option<&str>,
    ) -> Result<(), SqliteError> {
        let write = self.begin(session, Utc::now())?;
        write.set_branch_tag(branch, tag)?;
        write.commit()?;
        Ok(())
    }

    pub(crate) fn set_branch_archived(
        &self,
        session: &str,
        branch: ThreadId,
        archived: bool,
    ) -> Result<(), SqliteError> {
        let write = self.begin(session, Utc::now())?;
        write.set_branch_archived(branch, archived)?;
        write.commit()?;
        Ok(())
    }

    pub(crate) fn snapshot(&self) -> Result<rusqlite::Transaction<'_>, SqliteError> {
        Ok(self.connection.unchecked_transaction()?)
    }

    /// Materialize every stream at a single database snapshot. A standalone
    /// reader may outlive several writer epochs, so project its own snapshot.
    pub fn full_entries(&self, session_id: &str) -> Result<Vec<LogEntry>, SqliteError> {
        let _snapshot = self.snapshot()?;
        let Some(session) = self.session(session_id)? else {
            return Ok(Vec::new());
        };
        let timeline = if self.read_only {
            Timeline::default()
        } else {
            self.timeline.clone()
        };
        Ok(self
            .project_entries(session, &timeline)?
            .into_iter()
            .map(|(_, _, e)| e)
            .collect())
    }

    /// The session's threads and every entry with the thread
    /// it belongs to, in append order, at one snapshot.
    #[allow(clippy::type_complexity)]
    pub(crate) fn whole(
        &self,
        session_id: &str,
    ) -> Result<(Vec<ThreadRow>, Vec<(u64, ThreadId, LogEntry)>), SqliteError> {
        let Some(session) = self.session(session_id)? else {
            return Ok((Vec::new(), Vec::new()));
        };
        // Dropping the read transaction releases its snapshot without writes.
        let _snapshot = self.connection.unchecked_transaction()?;
        let mut threads = self.threads(session_id)?;
        if self.annotations(session_id)?.archived {
            for thread in &mut threads {
                thread.archived = true;
            }
        }
        Ok((threads, self.ordered_entries(session)?))
    }

    fn ordered_entries(&self, session: i64) -> Result<Vec<(u64, ThreadId, LogEntry)>, SqliteError> {
        self.project_entries(session, &self.timeline)
    }

    fn project_entries(
        &self,
        session: i64,
        timeline: &Timeline,
    ) -> Result<Vec<(u64, ThreadId, LogEntry)>, SqliteError> {
        timeline.load(&self.connection, session)?;
        let mut stmt = self.connection.prepare_cached(
            "SELECT e.thread, e.entry, e.seq FROM threads t JOIN entries e ON e.thread=t.id WHERE t.session = ?1"
        )?;
        let mut rows = stmt.query([session])?;
        let mut entries = Vec::new();
        while let Some(row) = rows.next()? {
            let thread = row.get(0)?;
            let cursor = timeline.cursor(thread, unsigned_column(row, 2)?);
            if cursor == u64::MAX {
                continue;
            }
            let text = row.get_ref(1)?.as_str().map_err(rusqlite::Error::from)?;
            entries.push((cursor, thread, parse_entry(text)?));
        }
        entries.sort_unstable_by_key(|r| r.0);
        Ok(entries)
    }

    /// The summed length of the session's entries as stored, in bytes. Read
    /// from the row headers, without any entry.
    pub(crate) fn entry_bytes(&self, session_id: &str) -> Result<u64, SqliteError> {
        let Some(session) = self.session(session_id)? else {
            return Ok(0);
        };
        Ok(self.connection.query_row(
            "SELECT COALESCE(SUM(octet_length(entry)), 0) FROM entries e JOIN threads t ON t.id=e.thread WHERE t.session = ?1",
            [session],
            |row| unsigned_column(row, 0),
        )?)
    }

    /// The session's threads, in the order they started. One that
    /// holds no entry ends at the entry it continues from, and the
    /// session's first at position `0` with an empty entry id.
    pub(crate) fn threads(&self, session_id: &str) -> Result<Vec<ThreadRow>, SqliteError> {
        let Some(session) = self.session(session_id)? else {
            return Ok(Vec::new());
        };
        self.timeline.load(&self.connection, session)?;
        let mut stmt = self.connection.prepare_cached(
            "SELECT th.id, th.kind, th.agent, th.parent, th.forked_at, th.last_seq, e.entry_id, th.history_only, th.label, th.archived
             FROM threads th INDEXED BY threads_session
             LEFT JOIN entries e ON e.thread = CASE WHEN th.last_seq = 0 THEN th.parent ELSE th.id END AND e.seq = CASE WHEN th.last_seq = 0 THEN th.forked_at ELSE th.last_seq END
             WHERE th.session = ?1 ORDER BY th.ordinal",
        )?;
        let mut rows = stmt.query(params![session])?;
        let mut threads = Vec::new();
        while let Some(row) = rows.next()? {
            let kind = row.get_ref(1)?.as_str().unwrap_or_default();
            let owner = match (kind, row.get::<_, Option<i64>>(2)?) {
                ("main", None) => AgentId::Main,
                ("sub", Some(agent)) => AgentId::Sub(usize::try_from(agent).map_err(|_| {
                    SqliteError::Invalid(format!("sub-agent number {agent} is out of range"))
                })?),
                (kind, _) => {
                    return Err(SqliteError::Invalid(format!(
                        "unknown thread kind {kind:?}"
                    )));
                }
            };
            let parent = match (
                row.get::<_, Option<ThreadId>>(3)?,
                row.get::<_, Option<i64>>(4)?,
            ) {
                (Some(thread), Some(_)) => Some((thread, unsigned_column(row, 4)?)),
                _ => None,
            };
            let parent = parent.map(|(owner, seq)| (owner, self.timeline.cursor(owner, seq)));
            let tip = unsigned_column(row, 5)?;
            let last_seq = if tip == 0 {
                parent.map_or(0, |p| p.1)
            } else {
                self.timeline.cursor(row.get(0)?, tip)
            };
            threads.push(ThreadRow {
                history_only: row.get(7)?,
                tag: row.get(8)?,
                archived: row.get(9)?,
                id: row.get(0)?,
                owner,
                parent,
                last_seq,
                last_entry_id: row.get::<_, Option<String>>(6)?.unwrap_or_default(),
            });
        }
        Ok(threads)
    }

    /// Visit the entries of `spans` without reading them, in
    /// append order or against it, until `visit` returns `false`. `kind`
    /// keeps the rows of one type. The spans may be of any threads
    /// and may lie in any order.
    ///
    /// Each thread is read in its own order through `entries_path`,
    /// one row at a time, and the nearest row of all spans is visited
    /// next. So a walk that stops early has read near where it stopped and
    /// the near end of each span, and nowhere else.
    pub(crate) fn walk(
        &self,
        spans: &[Span],
        descending: bool,
        kind: Option<&str>,
        mut visit: impl FnMut(Shape<'_>) -> bool,
    ) -> Result<(), SqliteError> {
        let mut fetch = self.connection.prepare_cached(&walk_sql(descending))?;
        let mut next = |span: &Span| -> Result<Option<(u64, String)>, SqliteError> {
            let within = params![
                span.thread,
                bound(self.timeline.local(span.thread, span.after)),
                bound(self.timeline.local(span.thread, span.upto)),
                kind
            ];
            let row = fetch.query_row(within, |row| {
                Ok((
                    self.timeline.cursor(span.thread, unsigned_column(row, 0)?),
                    row.get(1)?,
                ))
            });
            Ok(row.optional()?)
        };
        // What is left of each span that has a row left, with its next row.
        let mut fronts = Vec::with_capacity(spans.len());
        for span in spans {
            if let Some(row) = next(span)? {
                fronts.push((*span, row));
            }
        }
        loop {
            let seqs = fronts.iter().map(|(_, (seq, _))| *seq).enumerate();
            let nearest = if descending {
                seqs.max_by_key(|(_, seq)| *seq)
            } else {
                seqs.min_by_key(|(_, seq)| *seq)
            };
            let Some((index, seq)) = nearest else {
                return Ok(());
            };
            let (span, (_, kind)) = &mut fronts[index];
            let shape = Shape {
                seq,
                thread: span.thread,
                kind,
            };
            if !visit(shape) {
                return Ok(());
            }
            if descending {
                span.upto = seq - 1;
            } else {
                span.after = seq;
            }
            match next(span)? {
                Some(row) => fronts[index].1 = row,
                None => drop(fronts.swap_remove(index)),
            }
        }
    }

    /// The entries of `span`, each with its position, in append
    /// order. `state` keeps the state entries and passes over the entries
    /// between them.
    pub(crate) fn entries(
        &self,
        span: Span,
        state: bool,
    ) -> Result<Vec<(u64, LogEntry)>, SqliteError> {
        let mut stmt = self.connection.prepare_cached(&entries_sql(state))?;
        let mut rows = stmt.query(params![
            span.thread,
            bound(self.timeline.local(span.thread, span.after)),
            bound(self.timeline.local(span.thread, span.upto))
        ])?;
        let mut entries = Vec::new();
        while let Some(row) = rows.next()? {
            let text = row.get_ref(1)?.as_str().map_err(rusqlite::Error::from)?;
            entries.push((
                self.timeline.cursor(span.thread, unsigned_column(row, 0)?),
                parse_entry(text)?,
            ));
        }
        Ok(entries)
    }

    /// Visit the usage each completed model response of `span` reported,
    /// with the response's position, in append order. A response
    /// that failed or was cancelled reports nothing, unless `all` asks
    /// for what those spent too.
    ///
    /// The usage and the stop reason are read off `entries_usage`, which
    /// holds those two fields of every response. No entry is read.
    pub(crate) fn usage(
        &self,
        span: Span,
        all: bool,
        mut visit: impl FnMut(u64, aj_models::types::Usage),
    ) -> Result<(), SqliteError> {
        let mut stmt = self.connection.prepare_cached(USAGE_SQL)?;
        let mut rows = stmt.query(params![
            span.thread,
            bound(self.timeline.local(span.thread, span.after)),
            bound(self.timeline.local(span.thread, span.upto))
        ])?;
        while let Some(row) = rows.next()? {
            let (Some(usage), Some(stop)) = (
                row.get_ref(1)?
                    .as_str_or_null()
                    .map_err(rusqlite::Error::from)?,
                row.get_ref(2)?
                    .as_str_or_null()
                    .map_err(rusqlite::Error::from)?,
            ) else {
                continue;
            };
            let stop: serde::de::value::StrDeserializer<'_, serde_json::Error> =
                serde::de::IntoDeserializer::into_deserializer(stop);
            let stop: aj_models::types::StopReason = serde::Deserialize::deserialize(stop)?;
            if all || stop.completed() {
                visit(
                    self.timeline.cursor(span.thread, unsigned_column(row, 0)?),
                    serde_json::from_str(usage)?,
                );
            }
        }
        Ok(())
    }

    /// When the entry at `seq` was stored, `None` for an entry that does
    /// not say. Only that field of the entry is returned.
    pub(crate) fn timestamp(
        &self,
        session_id: &str,
        seq: u64,
    ) -> Result<Option<DateTime<Utc>>, SqliteError> {
        let Some(session) = self.session(session_id)? else {
            return Ok(None);
        };
        self.timeline.load(&self.connection, session)?;
        let Some((owner, local)) = self.timeline.address(session, seq) else {
            return Ok(None);
        };
        let text: Option<Option<String>> = self
            .connection
            .prepare_cached(&point_query("json_extract(entry, '$.timestamp')"))?
            .query_row(params![owner, bound(local)], |row| row.get(0))
            .optional()?;
        let parsed = text.flatten().and_then(|text| text.parse().ok());
        Ok(parsed)
    }

    /// Where the entry with entry id `id` sits, `None` when the session
    /// holds none.
    pub(crate) fn locate(
        &self,
        session_id: &str,
        id: &str,
    ) -> Result<Option<Located>, SqliteError> {
        let Some(session) = self.session(session_id)? else {
            return Ok(None);
        };
        self.timeline.load(&self.connection, session)?;
        Ok(self
            .connection
            .query_row(
                "SELECT seq, thread, json_extract(entry, '$.parent_id'), type,
                        json_extract(entry, '$.thread') = 'meta'
                 FROM entries WHERE entry_id = ?2 AND thread IN (SELECT id FROM threads WHERE session = ?1)",
                params![session, id],
                |row| {
                    Ok(Located {
                        seq: self.timeline.cursor(row.get(1)?,unsigned_column(row, 0)?),
                        thread: row.get(1)?,
                        parent_id: row.get(2)?,
                        kind: row.get(3)?,
                        meta: row.get::<_, Option<bool>>(4)?.unwrap_or(false),
                    })
                },
            )
            .optional()?)
    }

    /// The entries at `positions`, in append order.
    pub(crate) fn entries_at(
        &self,
        session_id: &str,
        positions: &[u64],
    ) -> Result<Vec<LogEntry>, SqliteError> {
        let Some(session) = self.session(session_id)? else {
            return Ok(Vec::new());
        };
        self.timeline.load(&self.connection, session)?;
        let mut stmt = self.connection.prepare_cached(&point_query("entry"))?;
        let mut entries = Vec::new();
        for &cursor in positions {
            if let Some((owner, seq)) = self.timeline.address(session, cursor)
                && let Some(text) = stmt
                    .query_row(params![owner, bound(seq)], |r| r.get::<_, String>(0))
                    .optional()?
            {
                entries.push(parse_entry(&text)?);
            }
        }
        Ok(entries)
    }

    /// How many messages the agents exchanged in the session, counted from
    /// an index, and when the last one was written, read from its entry.
    pub(crate) fn message_summary(&self, session_id: &str) -> Result<MessageSummary, SqliteError> {
        let Some(session) = self.session(session_id)? else {
            return Ok(MessageSummary {
                count: 0,
                last_at: None,
            });
        };
        let count = self.connection.query_row(
            &format!(
                "SELECT COUNT(*) FROM threads th
                 JOIN entries e INDEXED BY entries_path ON e.thread = th.id
                 WHERE th.session = ?1 AND e.type IN {}",
                *MESSAGES
            ),
            params![session],
            |row| unsigned_column(row, 0),
        )?;
        // The newest rows are walked until the first message among them.
        let last: Option<String> = self
            .connection
            .query_row(
                &format!(
                    "SELECT json_extract(entry, '$.timestamp') FROM entries
                     WHERE thread IN (SELECT id FROM threads WHERE session = ?1) AND type IN {} ORDER BY json_extract(entry, '$.timestamp') DESC LIMIT 1",
                    *MESSAGES
                ),
                params![session],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        Ok(MessageSummary {
            count: usize::try_from(count)
                .map_err(|_| SqliteError::Invalid("message count exceeds memory".into()))?,
            last_at: last
                .and_then(|text| DateTime::parse_from_rfc3339(&text).ok())
                .map(|time| time.with_timezone(&Utc)),
        })
    }

    /// Visit the session's entries of one type in append order, until
    /// `visit` returns `false`. `main_only` leaves out sub-agent
    /// threads. Rows of other types are passed over without their
    /// entries, and a scan that stops early has read no row far past
    /// where it stopped (see [`Self::walk`]).
    pub(crate) fn scan(
        &self,
        session_id: &str,
        kind: &str,
        main_only: bool,
        mut visit: impl FnMut(LogEntry) -> bool,
    ) -> Result<(), SqliteError> {
        let Some(session) = self.session(session_id)? else {
            return Ok(());
        };
        // One snapshot, so concurrent appends cannot keep the scan alive.
        let _snapshot = self.connection.unchecked_transaction()?;
        // A thread's entries come after the one it continues
        // from, which is what lets the walk leave it alone until then.
        self.timeline.load(&self.connection, session)?;
        let mut whole = self.connection.prepare_cached(
            "SELECT id, 0 FROM threads
             INDEXED BY threads_session
             WHERE session = ?1 AND (?2 = 0 OR kind = 'main')",
        )?;
        let spans = whole.query_map(params![session, main_only], |row| {
            Ok(Span {
                thread: row.get(0)?,
                after: unsigned_column(row, 1)?,
                upto: u64::MAX,
            })
        })?;
        let spans: Vec<Span> = spans.collect::<Result<_, _>>()?;
        let mut read_entry = self
            .connection
            .prepare_cached("SELECT entry FROM entries WHERE thread = ?1 AND seq = ?2")?;
        let mut failed = None;
        self.walk(&spans, false, Some(kind), |row| {
            let read = read_entry.query_row(
                params![row.thread, bound(self.timeline.local(row.thread, row.seq))],
                |row| row.get::<_, String>(0),
            );
            let parsed = read.map_err(SqliteError::from);
            match parsed.and_then(|text| parse_entry(&text)) {
                Ok(entry) => visit(entry),
                Err(error) => {
                    failed = Some(error);
                    false
                }
            }
        })?;
        failed.map_or(Ok(()), Err)
    }

    /// Read prompt text at one snapshot, in project/name order and newest
    /// entry first within each session. Unreadable sessions are skipped and
    /// cancellation discards the current session, including its attachments.
    pub(crate) fn scan_prompt_sessions(
        &self,
        all: bool,
        cancel: &dyn Fn() -> bool,
        mut visit: impl FnMut(&str, Vec<crate::prompt_history::RecordedPrompt>),
    ) -> Result<(), SqliteError> {
        // Keep a single snapshot, but do not materialize the store-wide
        // history view before displaying the first project's results.
        let scope = if all { "" } else { "WHERE project = ?1" };
        let mut statement = self.connection.prepare_cached(&format!(
            "SELECT project, name, updated_at, id FROM session_activity
             {scope} ORDER BY project, name",
        ))?;
        let mut inputs = self.connection.prepare_cached(
            "SELECT e.entry FROM threads t INDEXED BY threads_session
             JOIN entries e INDEXED BY entries_path ON e.thread = t.id
             WHERE t.session = ?1 AND t.kind = 'main' AND e.type = 'user'
             ORDER BY CASE WHEN json_valid(e.entry) THEN json_extract(e.entry, '$.timestamp') END DESC, e.thread DESC, e.seq DESC",
        )?;
        let mut sessions = statement.query(rusqlite::params_from_iter(
            (!all).then_some(&self.project_id),
        ))?;
        while let Some(row) = sessions.next()? {
            if cancel() {
                return Ok(());
            }
            let project = row.get::<_, String>(0)?;
            let session = row.get::<_, String>(1)?;
            let updated_at = time_column(row, 2);
            let mut rows = inputs.query([row.get::<_, i64>(3)?])?;
            let mut prompts = updated_at.map_err(SqliteError::from).map(|at| {
                (
                    crate::persistence::parse_session_id_created_at(&session).unwrap_or(at),
                    Vec::new(),
                )
            });
            while let Some(row) = rows.next()? {
                if cancel() {
                    return Ok(());
                }
                if let Ok((fallback, batch)) = &mut prompts {
                    match row
                        .get::<_, String>(0)
                        .map_err(SqliteError::from)
                        .and_then(|text| parse_entry(&text))
                    {
                        Ok(entry) => {
                            batch.extend(crate::prompt_history::recorded_prompt(&entry, *fallback))
                        }
                        Err(error) => {
                            prompts = Err(error);
                            break;
                        }
                    }
                }
            }
            if cancel() {
                return Ok(());
            }
            match prompts {
                Ok((_, prompts)) => visit(&project, prompts),
                Err(error) => tracing::debug!("skipping unreadable session {session}: {error}"),
            }
        }
        Ok(())
    }

    /// The session's pending rows, each with its thread, in the order
    /// they were saved.
    pub(crate) fn pending(
        &self,
        session_id: &str,
    ) -> Result<Vec<(ThreadId, PendingRow)>, SqliteError> {
        let Some(session) = self.session(session_id)? else {
            return Ok(Vec::new());
        };
        let mut statement = self.connection.prepare_cached(
            "SELECT thread, id, kind, body FROM pending WHERE thread IN (SELECT id FROM threads WHERE session = ?1) ORDER BY rowid",
        )?;
        let rows = statement.query_map(params![session], |row| {
            let pending = PendingRow {
                id: row.get(1)?,
                kind: row.get(2)?,
                body: row.get(3)?,
            };
            Ok((row.get(0)?, pending))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Save a pending row under its id, in its owner's thread (see
    /// [`owner_thread`]). A copy saved earlier keeps its place in the order
    /// and its thread, and takes the new body. A row whose entry the
    /// session already holds was delivered while the caller was saving
    /// it, so it is not saved again.
    ///
    /// Returns the thread the row is saved in, or `None` when it was
    /// delivered. An owner that names no thread of the session is an
    /// error.
    pub(crate) fn save_pending(
        &self,
        session_id: &str,
        owner: (AgentId, ThreadId),
        row: &PendingRow,
    ) -> Result<Option<ThreadId>, SqliteError> {
        let (tx, session) = self.write(session_id)?;
        let saved = insert_pending(&tx, session, owner, row)?;
        tx.commit()?;
        Ok(saved)
    }

    /// Drop one pending row that will not be delivered.
    pub(crate) fn delete_pending(
        &self,
        session_id: &str,
        thread: ThreadId,
        id: &str,
    ) -> Result<(), SqliteError> {
        let (tx, session) = self.write(session_id)?;
        tx.execute(
            "DELETE FROM pending WHERE thread = ?1 AND id = ?2 AND thread IN (SELECT id FROM threads WHERE session = ?3)",
            params![thread, id, session],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// The highest task ID allocated for a Main thread and its agents.
    pub(crate) fn last_task(&self, session_id: &str, main: ThreadId) -> Result<u64, SqliteError> {
        let Some(session) = self.session(session_id)? else {
            return Ok(0);
        };
        Ok(self.connection.query_row(
            "SELECT last_task FROM threads WHERE id = ?1 AND session = ?2 AND kind = 'main'",
            params![main, session],
            |row| unsigned_column(row, 0),
        )?)
    }

    /// Commit the new high-water mark before returning the task ID.
    pub(crate) fn allocate_task(
        &self,
        session_id: &str,
        main: ThreadId,
    ) -> Result<u64, SqliteError> {
        let (tx, session) = self.write(session_id)?;
        let id = tx
            .query_row(
                "UPDATE threads SET last_task = last_task + 1
                 WHERE id = ?1 AND session = ?2 AND kind = 'main' AND history_only = 0
                   AND last_task < 9223372036854775807 RETURNING last_task",
                params![main, session],
                |row| unsigned_column(row, 0),
            )
            .optional()?
            .ok_or_else(|| SqliteError::Invalid("task ids exhausted".into()))?;
        tx.commit()?;
        Ok(id)
    }

    /// Record a running task in its owner's thread, chosen as
    /// [`Self::save_pending`] chooses it, and that its id is taken. An owner
    /// that names no thread of the session and an id the thread
    /// already has a task under are errors, and record nothing.
    pub(crate) fn insert_task(
        &self,
        session_id: &str,
        owner: (AgentId, ThreadId),
        task: &TaskRow,
    ) -> Result<(), SqliteError> {
        let (tx, session) = self.write(session_id)?;
        let Some(thread) = owner_thread(&tx, session, owner)? else {
            return Err(SqliteError::NoThread(format!(
                "task {} of call {}",
                task.id, task.call_id
            )));
        };
        // Manual records also reserve numbers. The registry addresses
        // commands by number across the Main and all of its children.
        if tx.query_row(
            "WITH owner(main) AS (SELECT CASE kind WHEN 'main' THEN id ELSE parent END FROM threads WHERE id = ?1)
             SELECT EXISTS (SELECT 1 FROM owner JOIN threads t
                ON t.id = owner.main OR (t.parent = owner.main AND t.kind = 'sub')
                JOIN tasks task ON task.thread = t.id AND task.id = ?2)",
            params![thread, signed(task.id)?], |row| row.get::<_, bool>(0)
        )? {
            return Err(SqliteError::Invalid(format!("task {} already recorded", task.id)));
        }
        tx.execute(
            "INSERT INTO tasks (thread, id, call_id, command, pid,
                                process_start, output_path, exit_path, started_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                thread,
                signed(task.id)?,
                task.call_id,
                task.command,
                task.pid,
                signed(task.process_start)?,
                task.output_path,
                task.exit_path,
                timestamp(task.started_at),
            ],
        )?;
        reserve_task(&tx, thread, task.id)?;
        tx.commit()?;
        Ok(())
    }

    /// Atomically replace a command record with its notification. Some
    /// tasks, such as a sub-agent run, never have a command record.
    pub(crate) fn finish_task(
        &self,
        session_id: &str,
        owner: (AgentId, ThreadId),
        id: u64,
        row: &PendingRow,
    ) -> Result<Option<ThreadId>, SqliteError> {
        let (tx, session) = self.write(session_id)?;
        let saved = insert_pending(&tx, session, owner, row)?;
        tx.execute(
            "DELETE FROM tasks WHERE thread = ?1 AND id = ?2
             AND EXISTS (SELECT 1 FROM threads WHERE id = ?1 AND session = ?3)",
            params![owner.1, signed(id)?, session],
        )?;
        tx.commit()?;
        Ok(saved)
    }

    /// The running tasks recorded in one thread, in id order.
    pub(crate) fn tasks(
        &self,
        session_id: &str,
        thread: ThreadId,
    ) -> Result<Vec<TaskRow>, SqliteError> {
        let Some(session) = self.session(session_id)? else {
            return Ok(Vec::new());
        };
        let mut statement = self.connection.prepare_cached(
            "SELECT id, call_id, command, pid, process_start, output_path, exit_path, started_at
             FROM tasks WHERE thread = ?2 AND EXISTS (SELECT 1 FROM threads WHERE id = ?2 AND session = ?1) ORDER BY id",
        )?;
        let rows = statement.query_map(params![session, thread], |row| {
            Ok(TaskRow {
                id: unsigned_column(row, 0)?,
                call_id: row.get(1)?,
                command: row.get(2)?,
                pid: row.get(3)?,
                process_start: unsigned_column(row, 4)?,
                output_path: row.get(5)?,
                exit_path: row.get(6)?,
                started_at: time_column(row, 7)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// The session's sub-agent threads that hold a task record
    /// or a pending row, an unfinished run, or a working turn. Each row
    /// includes whether the turn is stored as working.
    pub(crate) fn sub_threads_with_work(
        &self,
        session_id: &str,
    ) -> Result<Vec<(ThreadId, bool)>, SqliteError> {
        let Some(session) = self.session(session_id)? else {
            return Ok(Vec::new());
        };
        let mut statement = self.connection.prepare_cached(SUB_THREADS_WITH_WORK_SQL)?;
        let rows = statement.query_map([session], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// The stored turn state of one thread.
    pub(crate) fn turn(
        &self,
        session_id: &str,
        thread: ThreadId,
    ) -> Result<crate::TurnState, SqliteError> {
        let Some(session) = self.session(session_id)? else {
            return Ok(crate::TurnState::Idle);
        };
        let turn: String = self.connection.query_row(
            "SELECT turn FROM threads WHERE session = ?1 AND id = ?2",
            params![session, thread],
            |row| row.get(0),
        )?;
        crate::TurnState::parse(&turn)
            .ok_or_else(|| SqliteError::Invalid(format!("unknown turn state {turn:?}")))
    }

    /// Record the turn state of one of the session's threads.
    pub(crate) fn set_turn(
        &self,
        session_id: &str,
        thread: ThreadId,
        turn: crate::TurnState,
    ) -> Result<(), SqliteError> {
        let (tx, session) = self.write(session_id)?;
        let set = tx.execute(
            "UPDATE threads SET turn = ?3 WHERE session = ?1 AND id = ?2",
            params![session, thread, turn.stored()],
        )?;
        if set != 1 {
            return Err(SqliteError::Invalid(format!(
                "session {session_id:?} has no thread {thread} to hold a turn"
            )));
        }
        tx.commit()?;
        Ok(())
    }

    /// Set how long a statement waits, blocking its thread, for another
    /// connection's lock before it fails as busy.
    pub(crate) fn set_busy_timeout(&self, timeout: Duration) -> Result<(), SqliteError> {
        Ok(self.connection.busy_timeout(timeout)?)
    }

    /// Make this connection's entry inserts fail inside their transaction.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn refuse_entry_writes(&self) {
        self.connection
            .execute_batch(
                "CREATE TEMP TRIGGER IF NOT EXISTS refuse_entries BEFORE INSERT ON main.entries
                 BEGIN SELECT RAISE(ABORT, 'injected entry write failure'); END;",
            )
            .expect("install the entry fault");
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn refuse_task_allocations(&self, refuse: bool) {
        let mut sql = String::from("DROP TRIGGER IF EXISTS refuse_task_allocation;");
        if refuse {
            sql.push_str(
                "CREATE TRIGGER refuse_task_allocation BEFORE UPDATE OF last_task ON threads
                BEGIN SELECT RAISE(ABORT, 'injected task allocation failure'); END;",
            );
        }
        self.connection
            .execute_batch(&sql)
            .expect("install the allocation fault");
    }

    /// Make every connection's entry inserts fail, or none.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn refuse_every_entry_write(&self, refuse: bool) {
        let mut sql = String::from("DROP TRIGGER IF EXISTS refuse_every_entry;");
        if refuse {
            sql.push_str(
                "CREATE TRIGGER refuse_every_entry BEFORE INSERT ON entries
                 BEGIN SELECT RAISE(ABORT, 'injected entry write failure'); END;",
            );
        }
        self.connection
            .execute_batch(&sql)
            .expect("install the entry fault");
    }

    /// Make every connection's write of a turn's end fail, or none.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn refuse_turn_end_writes(&self, refuse: bool) {
        let mut sql = String::from("DROP TRIGGER IF EXISTS refuse_turn_end;");
        if refuse {
            sql.push_str(
                "CREATE TRIGGER refuse_turn_end BEFORE UPDATE OF turn ON threads
                 WHEN NEW.turn <> 'working'
                 BEGIN SELECT RAISE(ABORT, 'injected turn write failure'); END;",
            );
        }
        self.connection
            .execute_batch(&sql)
            .expect("install the turn fault");
    }

    /// Make every connection's label and archive writes fail.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn refuse_annotation_writes(&self) {
        self.connection
            .execute_batch(
                "CREATE TRIGGER refuse_annotations BEFORE UPDATE OF archived ON sessions
                 BEGIN SELECT RAISE(ABORT, 'injected annotation write failure'); END;
                 CREATE TRIGGER refuse_thread_annotations BEFORE UPDATE OF label, archived ON threads
                 BEGIN SELECT RAISE(ABORT, 'injected annotation write failure'); END;",
            )
            .expect("install the annotation fault");
    }

    /// Make every connection's pending-row writes fail.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn refuse_pending_writes(&self) {
        self.connection
            .execute_batch(
                "CREATE TRIGGER refuse_pending_insert BEFORE INSERT ON pending
                 BEGIN SELECT RAISE(ABORT, 'injected pending write failure'); END;
                 CREATE TRIGGER refuse_pending_delete BEFORE DELETE ON pending
                 BEGIN SELECT RAISE(ABORT, 'injected pending write failure'); END;",
            )
            .expect("install the pending fault");
    }

    /// The id and pid of every task recorded for the session, in id order.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn all_tasks(&self, session_id: &str) -> Result<Vec<(usize, u32)>, SqliteError> {
        let Some(session) = self.session(session_id)? else {
            return Ok(Vec::new());
        };
        let mut statement = self
            .connection
            .prepare("SELECT id, pid FROM tasks WHERE thread IN (SELECT id FROM threads WHERE session = ?1) ORDER BY id, thread")?;
        let rows = statement.query_map([session], |row| {
            let id = unsigned_column(row, 0)?;
            Ok((usize::try_from(id).unwrap_or(usize::MAX), row.get(1)?))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Everything the session stores beside its entries, one line per
    /// row: each thread with its turn, each pending row, each
    /// task record. Two sessions with equal entries and equal rows are
    /// the same to the next open.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn rows(&self, session_id: &str) -> Result<Vec<String>, SqliteError> {
        let Some(session) = self.session(session_id)? else {
            return Ok(Vec::new());
        };
        let mut lines = Vec::new();
        for sql in [
            "SELECT 'thread ' || hex(id) || ' ' || kind || ' ' || IFNULL(agent, '-')
                 || ' ' || turn
                 FROM threads WHERE session = ?1 ORDER BY ordinal",
            "SELECT 'pending ' || hex(thread) || ' ' || id || ' ' || kind || ' ' || body
                 FROM pending WHERE thread IN (SELECT id FROM threads WHERE session = ?1) ORDER BY rowid",
            "SELECT 'task ' || hex(thread) || ' ' || id || ' ' || call_id || ' ' || pid
                 FROM tasks WHERE thread IN (SELECT id FROM threads WHERE session = ?1) ORDER BY id, thread",
        ] {
            let mut statement = self.connection.prepare(sql)?;
            let rows = statement.query_map([session], |row| row.get::<_, String>(0))?;
            for row in rows {
                lines.push(row?);
            }
        }
        Ok(lines)
    }

    /// Make every entry of sub-agent `agent`'s runs unreadable and store
    /// their turns as working, so the next open has to read them. What is
    /// left is JSON and no entry: `entries_usage` reads fields out of a
    /// response's entry, so SQLite refuses one that is not JSON at all.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn damage_sub_agent(
        &self,
        session_id: &str,
        agent: usize,
    ) -> Result<(), SqliteError> {
        let session = self.session(session_id)?;
        let session = session.ok_or_else(|| SqliteError::SessionNotFound(session_id.to_owned()))?;
        let runs = "SELECT id FROM threads WHERE session = ?1 AND kind = 'sub' AND agent = ?2";
        let agent = limit_integer(agent)?;
        self.connection.execute(
            &format!("UPDATE entries SET entry = '{{}}' WHERE thread IN ({runs})"),
            params![session, agent],
        )?;
        self.connection.execute(
            &format!("UPDATE threads SET turn = 'working' WHERE id IN ({runs})"),
            params![session, agent],
        )?;
        Ok(())
    }

    /// The pid of every task recorded in the project.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn all_task_pids(&self) -> Result<Vec<u32>, SqliteError> {
        let mut statement = self.connection.prepare(
            "SELECT t.pid FROM tasks t JOIN threads th ON th.id = t.thread JOIN session_activity s ON s.id = th.session
             WHERE s.project = ?1",
        )?;
        let rows = statement.query_map([&self.project_id], |row| row.get(0))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Make every connection's task-row inserts or deletes fail.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn refuse_task_writes(&self, insert: bool, delete: bool) {
        let mut sql = String::from(
            "DROP TRIGGER IF EXISTS refuse_task_insert; DROP TRIGGER IF EXISTS refuse_task_delete;",
        );
        if insert {
            sql.push_str(
                "CREATE TRIGGER refuse_task_insert BEFORE INSERT ON tasks
                 BEGIN SELECT RAISE(ABORT, 'injected task write failure'); END;",
            );
        }
        if delete {
            sql.push_str(
                "CREATE TRIGGER refuse_task_delete BEFORE DELETE ON tasks
                 BEGIN SELECT RAISE(ABORT, 'injected task write failure'); END;",
            );
        }
        self.connection
            .execute_batch(&sql)
            .expect("install the task fault");
    }

    /// Lift [`Self::refuse_pending_writes`].
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn allow_pending_writes(&self) {
        self.connection
            .execute_batch(
                "DROP TRIGGER IF EXISTS refuse_pending_insert;
                 DROP TRIGGER IF EXISTS refuse_pending_delete;",
            )
            .expect("remove the pending fault");
    }

    /// Lift [`Self::refuse_annotation_writes`].
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn allow_annotation_writes(&self) {
        self.connection
            .execute_batch("DROP TRIGGER IF EXISTS refuse_annotations; DROP TRIGGER IF EXISTS refuse_thread_annotations;")
            .expect("remove the annotation fault");
    }

    /// The row id of a stored session.
    fn session(&self, session_id: &str) -> Result<Option<i64>, SqliteError> {
        validate_session_id(session_id)?;
        session_row(&self.connection, &self.project_id, session_id)
    }

    fn ensure_writable(&self) -> Result<(), SqliteError> {
        if self.read_only {
            Err(SqliteError::ReadOnly)
        } else {
            Ok(())
        }
    }

    /// Begin a write of a stored session: a write transaction and the
    /// session's row id. A session that is not stored is
    /// [`SqliteError::SessionNotFound`]. Nothing changes unless the caller
    /// commits.
    fn write(&self, session_id: &str) -> Result<(rusqlite::Transaction<'_>, i64), SqliteError> {
        validate_session_id(session_id)?;
        self.ensure_writable()?;
        let tx =
            rusqlite::Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)?;
        let Some(session) = self.session(session_id)? else {
            return Err(SqliteError::SessionNotFound(session_id.to_owned()));
        };
        Ok((tx, session))
    }
}

/// Read-only health check of a session database: its format, SQLite's own integrity check, and foreign keys. Returns one line
/// per problem. It verifies storage, not what the entries mean, and neither
/// migrates nor repairs.
pub(crate) fn check_database(database_path: &Path) -> Result<Vec<String>, SqliteError> {
    let connection = Connection::open_with_flags(database_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    connection.busy_timeout(BUSY_TIMEOUT)?;
    let mut problems = Vec::new();
    match pending_migrations(&connection) {
        Ok(pending) if pending.is_empty() => {}
        Ok(pending) => {
            let names: Vec<_> = pending.iter().map(|(name, _)| *name).collect();
            problems.push(format!(
                "not yet migrated: {} (opening a session applies it)",
                names.join(", ")
            ));
        }
        Err(error @ (SqliteError::Version(_) | SqliteError::Format)) => {
            problems.push(error.to_string());
        }
        Err(error) => return Err(error),
    }
    let mut integrity = connection.prepare_cached("PRAGMA integrity_check")?;
    for line in integrity.query_map([], |row| row.get::<_, String>(0))? {
        let line = line?;
        if line != "ok" {
            problems.push(format!("integrity: {line}"));
        }
    }
    let mut foreign_keys = connection.prepare_cached("PRAGMA foreign_key_check")?;
    for table in foreign_keys.query_map([], |row| row.get::<_, String>(0))? {
        problems.push(format!("foreign key violation in table {}", table?));
    }
    Ok(problems)
}

/// Every task record of a session database, across its projects and
/// sessions, each with its project and session: by project and session,
/// in id order. Read-only.
pub(crate) fn task_records(
    database_path: &Path,
) -> Result<Vec<(String, String, crate::TaskRecord)>, SqliteError> {
    let connection = Connection::open_with_flags(database_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    connection.busy_timeout(BUSY_TIMEOUT)?;
    let mut statement = connection.prepare(
        "SELECT s.project, s.name, th.agent, t.id, t.call_id, t.command, t.pid,
                t.process_start, t.output_path, t.exit_path, t.started_at
         FROM tasks t
         JOIN threads th ON th.id = t.thread
         JOIN session_activity s ON s.id = th.session
         ORDER BY s.project, s.name, t.id, t.thread",
    )?;
    let rows = statement.query_map([], |row| {
        let agent = optional_unsigned_column(row, 2)?;
        let narrow = |wide: u64| usize::try_from(wide).unwrap_or(usize::MAX);
        let task = crate::TaskRecord {
            id: narrow(unsigned_column(row, 3)?),
            owner: agent.map_or(AgentId::Main, |agent| AgentId::Sub(narrow(agent))),
            call_id: row.get(4)?,
            command: row.get(5)?,
            pid: row.get(6)?,
            process_start: unsigned_column(row, 7)?,
            output_path: row.get::<_, String>(8)?.into(),
            exit_path: row.get::<_, String>(9)?.into(),
            started_at: time_column(row, 10)?,
        };
        Ok((row.get(0)?, row.get(1)?, task))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn configure(connection: &Connection) -> Result<(), SqliteError> {
    connection.busy_timeout(BUSY_TIMEOUT)?;
    connection.pragma_update(None, "foreign_keys", true)?;
    // A commit survives a process crash. The newest ones can be lost when
    // the host loses power, which keeps the write lock short for the other
    // processes that share this database.
    connection.pragma_update(None, "synchronous", "NORMAL")?;
    // The write-ahead log is truncated to this at a checkpoint, so one
    // large commit, an import for example, does not leave it large.
    connection.pragma_update(None, "journal_size_limit", WAL_SIZE_LIMIT)?;
    // Every statement this store runs stays compiled on its connection.
    connection.set_prepared_statement_cache_capacity(64);
    Ok(())
}

/// The migrations `connection`'s database lacks. A database is refused when
/// it holds tables without a count, or counts more migrations than this build
/// knows, which is a newer build's database.
fn pending_migrations(
    connection: &Connection,
) -> Result<&'static [(&'static str, &'static str)], SqliteError> {
    let version: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version == 0 {
        let empty: bool = connection.query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM sqlite_master)",
            [],
            |row| row.get(0),
        )?;
        if !empty {
            return Err(SqliteError::Version(0));
        }
    }
    let applied = usize::try_from(version).map_err(|_| SqliteError::Version(version))?;
    let pending = MIGRATIONS
        .get(applied..)
        .ok_or(SqliteError::Version(version))?;
    // The count alone cannot tell this build's migrations from another
    // lineage's: a build of a branch whose migration of the same number
    // has other text leaves the count right and the tables wrong. A test
    // pins this build's own migrations. Only this check sees a database
    // that such a build wrote.
    let stamped: i64 = connection.query_row("PRAGMA application_id", [], |row| row.get(0))?;
    if stamped != fingerprint(&MIGRATIONS[..applied]) {
        return Err(SqliteError::Format);
    }
    Ok(pending)
}

/// What a database that applied exactly `migrations` carries in `PRAGMA
/// application_id`: a hash of their text, `0` for none.
fn fingerprint(migrations: &[(&str, &str)]) -> i64 {
    if migrations.is_empty() {
        return 0;
    }
    // FNV-1a, kept positive and nonzero so it reads back as it was set.
    let mut hash: u32 = 0x811c_9dc5;
    for byte in migrations.iter().flat_map(|(_, sql)| sql.bytes()) {
        hash = (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193);
    }
    i64::from(hash >> 1 | 1)
}

fn migration_uuid(created: Option<DateTime<Utc>>) -> uuid::Uuid {
    match created.filter(|dt| dt.timestamp() >= 0) {
        Some(dt) => uuid::Uuid::new_v7(uuid::Timestamp::from_unix_time(
            dt.timestamp().try_into().expect("nonnegative timestamp"),
            dt.timestamp_subsec_nanos(),
            0,
            0,
        )),
        None => uuid::Uuid::now_v7(),
    }
}

/// Capture each old address once so every foreign key gets the same UUID.
/// A thread without entries has no recorded creation time.
fn map_thread_ids(db: &Connection) -> Result<(), SqliteError> {
    db.execute_batch(
        "CREATE TEMP TABLE thread_ids(old_id INTEGER PRIMARY KEY,uuid BLOB NOT NULL) STRICT;",
    )?;
    let mut threads = db.prepare("SELECT t.id, (SELECT CASE WHEN json_valid(entry) THEN json_extract(entry,'$.timestamp') END FROM entries WHERE thread=t.id ORDER BY seq LIMIT 1) FROM threads t")?;
    let mut insert = db.prepare("INSERT INTO thread_ids VALUES (?1,?2)")?;
    let mut rows = threads.query([])?;
    while let Some(row) = rows.next()? {
        let id = migration_uuid(
            row.get_ref(1)?
                .as_str()
                .ok()
                .and_then(|s| s.parse::<DateTime<Utc>>().ok()),
        );
        insert.execute(params![row.get::<_, i64>(0)?, id])?;
    }
    Ok(())
}

/// The upgrade runs before any host takes a session lock. Existing foreign
/// keys point at the stable row, not the name used in the lock path.
fn map_session_ids(db: &Connection) -> Result<(), SqliteError> {
    db.execute_batch("CREATE TEMP TABLE new_session_ids(session INTEGER PRIMARY KEY,uuid TEXT UNIQUE NOT NULL) STRICT;")?;
    let mut sessions =
        db.prepare("SELECT id,name,created_at,COUNT(*) OVER (PARTITION BY name) FROM sessions")?;
    let mut insert = db.prepare("INSERT INTO new_session_ids VALUES (?1,?2)")?;
    let mut rows = sessions.query([])?;
    while let Some(row) = rows.next()? {
        let name = row.get_ref(1)?.as_str().map_err(rusqlite::Error::from)?;
        if row.get::<_, i64>(3)? == 1
            && uuid::Uuid::try_parse(name).is_ok_and(|id| {
                id.get_version() == Some(uuid::Version::SortRand) && id.to_string() == name
            })
        {
            continue;
        }
        // Before schema 009, created_at held the last update, not creation.
        let created = crate::session_created_at(name).or_else(|| {
            row.get_ref(2)
                .ok()?
                .as_str()
                .ok()?
                .parse::<DateTime<Utc>>()
                .ok()
        });
        let uuid = migration_uuid(created);
        insert.execute(params![row.get::<_, i64>(0)?, uuid.to_string()])?;
    }
    Ok(())
}

/// Apply every migration the database lacks, each in its own transaction
/// together with the count of it. Safe against a concurrent migrator: the
/// write lock orders them and the second finds nothing left to do. It waits
/// for the first no longer than any other write waits.
fn migrate(connection: &mut Connection) -> Result<(), SqliteError> {
    loop {
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let pending = pending_migrations(&tx)?;
        let Some((_, sql)) = pending.first() else {
            return Ok(());
        };
        let applied = MIGRATIONS.len() - pending.len() + 1;
        match applied {
            12 => map_thread_ids(&tx)?,
            13 => map_session_ids(&tx)?,
            _ => {}
        }
        tx.execute_batch(sql)?;
        tx.pragma_update(
            None,
            "user_version",
            i64::try_from(applied).expect("few migrations"),
        )?;
        tx.pragma_update(None, "application_id", fingerprint(&MIGRATIONS[..applied]))?;
        tx.commit()?;
    }
}

// Readers may discover the database as soon as its name exists. Build and close
// the initial WAL database privately before publishing that name, so readers
// never observe an incomplete schema or race a journal-mode switch. Closing the
// sole private connection checkpoints the schema into the main file before it
// moves, so no WAL sidecars need to move with it. A competing
// creator may win the no-replace publication; its complete database is then used.
fn install_database(directory: &Path, path: &Path) -> Result<(), SqliteError> {
    let temporary = tempfile::Builder::new()
        .prefix(".sessions-")
        .tempfile_in(directory)?;
    let mut connection = Connection::open(temporary.path())?;
    configure(&connection)?;
    connection.pragma_update(None, "journal_mode", "WAL")?;
    migrate(&mut connection)?;
    connection.close().map_err(|(_, error)| error)?;
    temporary.as_file().sync_all()?;
    match temporary.persist_noclobber(path) {
        Ok(_) => {
            std::fs::File::open(directory)?.sync_all()?;
        }
        Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.error.into()),
    }
    Ok(())
}

// SQLite replays a write-ahead log into whatever database carries its name, so
// a log left by a database that was moved away or lost would be applied to the
// new one. A log that belongs to a database another process has just created
// is not a leftover, hence the second look for the database.
fn refuse_leftovers(path: &Path) -> Result<(), SqliteError> {
    for suffix in ["-wal", "-shm"] {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        let leftover = std::path::PathBuf::from(name);
        if leftover.try_exists()? && !path.try_exists()? {
            return Err(SqliteError::Leftover(leftover));
        }
    }
    Ok(())
}

/// The `kind` and `agent` columns of a thread of `owner`'s entries.
fn thread_kind(owner: AgentId) -> (&'static str, Option<usize>) {
    match owner {
        AgentId::Main => ("main", None),
        AgentId::Sub(agent) => ("sub", Some(agent)),
    }
}

/// The thread `owner`'s work belongs to, `None` when the session has no
/// such thread. A pending row or a task record is for an agent and names
/// the thread it belongs to: the main thread the agent's writer is on,
/// or a sub-agent's run on the branch its writer is on. Run inside the
/// caller's write transaction.
fn owner_thread(
    connection: &Connection,
    session: i64,
    owner: (AgentId, ThreadId),
) -> Result<Option<ThreadId>, SqliteError> {
    let (agent, thread) = owner;
    let (kind, _) = thread_kind(agent);
    let found = connection.query_row(
        "SELECT id FROM threads WHERE id = ?2 AND session = ?1 AND kind = ?3",
        params![session, thread, kind],
        |row| row.get(0),
    );
    Ok(found.optional()?)
}

/// A command recorded without a preceding allocation also reserves its
/// number. A sub-agent draws from its spawning Main, not the fork parent
/// of a Main thread.
fn reserve_task(connection: &Connection, thread: ThreadId, id: u64) -> Result<(), SqliteError> {
    let count = connection.execute(
        "UPDATE threads SET last_task = MAX(last_task, ?2)
         WHERE kind = 'main' AND id = (
             SELECT CASE kind WHEN 'main' THEN id ELSE parent END FROM threads WHERE id = ?1
         )",
        params![thread, signed(id)?],
    )?;
    if count != 1 {
        return Err(SqliteError::NoThread(format!(
            "task {id} has no Main thread"
        )));
    }
    Ok(())
}

fn signed(value: u64) -> Result<i64, SqliteError> {
    i64::try_from(value).map_err(|_| SqliteError::Invalid("integer exceeds SQLite range".into()))
}

/// Save `row` in its owner's thread inside the caller's write
/// transaction (see [`SqliteStore::save_pending`]).
fn insert_pending(
    connection: &Connection,
    session: i64,
    owner: (AgentId, ThreadId),
    row: &PendingRow,
) -> Result<Option<ThreadId>, SqliteError> {
    let delivered: bool = connection.query_row(
        "SELECT EXISTS (SELECT 1 FROM entries e JOIN threads t ON e.thread=t.id WHERE t.session = ?1 AND e.entry_id = ?2)",
        params![session, row.id],
        |row| row.get(0),
    )?;
    if delivered {
        return Ok(None);
    }
    let Some(thread) = owner_thread(connection, session, owner)? else {
        return Err(SqliteError::NoThread(format!("pending row {:?}", row.id)));
    };
    // A copy saved earlier answers with the thread it stays in.
    let saved = connection.query_row(
        "INSERT INTO pending (thread, id, kind, body)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (thread, id) DO UPDATE SET kind = excluded.kind, body = excluded.body
         RETURNING thread",
        params![thread, row.id, row.kind, row.body],
        |row| row.get(0),
    )?;
    Ok(Some(saved))
}

fn validate_project_id(id: &str) -> Result<(), SqliteError> {
    if id.is_empty() {
        Err(SqliteError::Invalid("empty project identity".into()))
    } else {
        Ok(())
    }
}

pub(crate) fn validate_tag(tag: Option<&str>) -> Result<(), SqliteError> {
    if let Some(tag) = tag
        && crate::tag::normalize_tag(tag).ok().flatten().as_deref() != Some(tag)
    {
        return Err(SqliteError::Invalid(
            "tag is not a normalized thread label".into(),
        ));
    }
    Ok(())
}

fn validate_session_id(id: &str) -> Result<(), SqliteError> {
    if crate::id::is_valid_session_id(id) {
        Ok(())
    } else {
        Err(SqliteError::InvalidSessionId(id.to_owned()))
    }
}

fn integer(value: u64) -> Result<i64, SqliteError> {
    i64::try_from(value).map_err(|_| SqliteError::Invalid("integer exceeds SQLite range".into()))
}

fn limit_integer(value: usize) -> Result<i64, SqliteError> {
    i64::try_from(value).map_err(|_| SqliteError::Invalid("integer exceeds SQLite range".into()))
}

fn unsigned_column(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<u64> {
    let value: i64 = row.get(index)?;
    u64::try_from(value).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(index, value))
}

fn optional_unsigned_column(
    row: &rusqlite::Row<'_>,
    index: usize,
) -> rusqlite::Result<Option<u64>> {
    let value: Option<i64> = row.get(index)?;
    value
        .map(|value| {
            u64::try_from(value).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(index, value))
        })
        .transpose()
}

/// A position as a query bound. One past what SQLite can count bounds
/// nothing.
fn bound(seq: u64) -> i64 {
    i64::try_from(seq).unwrap_or(i64::MAX)
}

/// A fixed-width UTC timestamp, so stored times compare as text.
fn timestamp(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Micros, true)
}

fn parse_entry(text: &str) -> Result<LogEntry, SqliteError> {
    Ok(LogEntry::from_json(text)?)
}

/// The row type of an entry ([`crate::log::LogEntryKind::row_type`]).
///
/// A state entry of a type [`threads::STATE_TYPES`] does not name is
/// refused. A reader finds the state entries before its window by that
/// list, so a row outside it would be stored and then not read.
fn row_type(entry: &LogEntry) -> Result<&'static str, SqliteError> {
    let kind = entry.entry.row_type();
    if !entry.entry.is_message() && !threads::STATE_TYPES.contains(&kind) {
        return Err(SqliteError::Invalid(format!(
            "entry {:?} has type {kind:?}, which the store does not file",
            entry.id
        )));
    }
    Ok(kind)
}

fn time_column(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<DateTime<Utc>> {
    let text: String = row.get(index)?;
    let time = DateTime::parse_from_rfc3339(&text).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })?;
    Ok(time.with_timezone(&Utc))
}

fn metadata_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<(i64, SessionMetadata)> {
    let updated_at = time_column(row, 3)?;
    Ok((
        row.get(0)?,
        SessionMetadata {
            id: row.get(1)?,
            last_seq: unsigned_column(row, 2)?,
            updated_at,
        },
    ))
}

/// The row id of a stored session.
fn session_row(
    connection: &Connection,
    project_id: &str,
    session_id: &str,
) -> Result<Option<i64>, SqliteError> {
    Ok(connection
        .query_row(
            "SELECT id FROM sessions WHERE project = ?1 AND name = ?2",
            params![project_id, session_id],
            |row| row.get(0),
        )
        .optional()?)
}

/// A stored session with its row id.
fn stored_session(
    connection: &Connection,
    project_id: &str,
    session_id: &str,
) -> Result<Option<(i64, SessionMetadata)>, SqliteError> {
    Ok(connection
        .query_row(
            "SELECT id, name, last_seq, updated_at FROM session_activity
             WHERE project = ?1 AND name = ?2",
            params![project_id, session_id],
            metadata_row,
        )
        .optional()?)
}

/// Each entry of a batch as it is stored. Done before the write
/// transaction, so the database is not held while a large batch, an import
/// for example, is serialized.
fn serialize(entries: &[&LogEntry]) -> Result<Vec<String>, SqliteError> {
    let entries = entries.iter().map(serde_json::to_string);
    Ok(entries.collect::<Result<_, _>>()?)
}

impl Write<'_> {
    /// Name a Main thread, including one created by this transaction.
    pub(crate) fn set_branch_tag(
        &self,
        branch: ThreadId,
        tag: Option<&str>,
    ) -> Result<(), SqliteError> {
        validate_tag(tag)?;
        self.annotate_branch(branch, "label", &tag)
    }

    /// Archive a Main thread, including one created by this transaction.
    pub(crate) fn set_branch_archived(
        &self,
        branch: ThreadId,
        archived: bool,
    ) -> Result<(), SqliteError> {
        self.annotate_branch(branch, "archived", &archived)
    }

    fn annotate_branch(
        &self,
        branch: ThreadId,
        column: &str,
        value: &dyn rusqlite::ToSql,
    ) -> Result<(), SqliteError> {
        let changed = self.tx.execute(
            &format!(
                "UPDATE threads SET {column} = ?3
                      WHERE session = ?1 AND id = ?2 AND kind = 'main' AND NOT history_only"
            ),
            params![self.session, branch, value],
        )?;
        if changed == 0 {
            return Err(SqliteError::Invalid(format!(
                "session {:?} has no branch {branch}",
                self.metadata.id
            )));
        }
        Ok(())
    }

    /// Create a main thread that continues from no entry: the first
    /// thread of a session. It holds no entry yet.
    pub(crate) fn root(&self) -> Result<ThreadId, SqliteError> {
        let id = ThreadId::now_v7();
        self.tx.execute(
            "INSERT INTO threads (id, ordinal, session, kind, last_seq, label) VALUES (?3, (SELECT COALESCE(MAX(ordinal),0)+1 FROM threads WHERE session=?1), ?1, 'main', 0, ?2)",
            params![self.session, self.initial_tag,id],
        )?;
        self.changes.borrow_mut().threads.push((id, None));
        Ok(id)
    }

    /// Create a main thread that continues from the entry at position
    /// `at` of `thread`. It holds no entry yet.
    pub(crate) fn fork(&self, thread: ThreadId, at: u64) -> Result<ThreadId, SqliteError> {
        self.start_thread(AgentId::Main, thread, at)
    }

    /// Create the thread of a run of sub-agent `agent`, spawned at the
    /// entry at position `at` of `thread`. It holds no entry yet.
    pub(crate) fn start_run(
        &self,
        agent: usize,
        thread: ThreadId,
        at: u64,
    ) -> Result<ThreadId, SqliteError> {
        self.start_thread(AgentId::Sub(agent), thread, at)
    }

    /// An empty thread of `owner` ends where it starts. One whose fork
    /// point is not an entry of `thread` in this session is refused.
    fn start_thread(
        &self,
        owner: AgentId,
        thread: ThreadId,
        at: u64,
    ) -> Result<ThreadId, SqliteError> {
        let (kind, agent) = thread_kind(owner);
        let agent = agent.map(limit_integer).transpose()?;
        let local = self
            .changes
            .borrow()
            .entries
            .iter()
            .find(|(t, _, p)| *t == thread && *p == at)
            .map(|(_, n, _)| *n)
            .or_else(|| {
                let n = self.timeline.local(thread, at);
                (self.timeline.cursor(thread, n) == at).then_some(n)
            })
            .ok_or_else(|| SqliteError::Invalid("fork point is not on this thread".into()))?;
        let id = ThreadId::now_v7();
        let started = self
            .tx
            .prepare_cached(
                "INSERT INTO threads (id, ordinal, session, kind, agent, parent, forked_at, last_seq)
                 SELECT ?6, (SELECT COALESCE(MAX(ordinal),0)+1 FROM threads WHERE session=?3), t.session, ?1, ?2, e.thread, e.seq, 0 FROM entries e JOIN threads t ON t.id=e.thread
                 WHERE t.session = ?3 AND e.seq = ?4 AND e.thread = ?5",
            )?
            .execute(params![kind, agent, self.session, integer(local)?, thread,id])?;
        if started != 1 {
            return Err(SqliteError::Invalid(format!(
                "session {:?} has no entry at position {at} of thread {thread} to continue from",
                self.metadata.id
            )));
        }
        self.changes
            .borrow_mut()
            .threads
            .push((id, (owner != AgentId::Main).then_some(thread)));
        Ok(id)
    }

    /// Append `entries` to `thread`, after the session's last entry, and
    /// answer the position of each. An entry that carries the id of a
    /// pending row delivers it: the row is removed. Each entry leaves
    /// the thread's turn in the state [`crate::turn::after`] gives.
    ///
    /// A meta entry goes to the session's first thread and does not
    /// become its last entry (see [`threads::ends_thread`]).
    ///
    /// A thread that is not the session's, or not of the agent the entry
    /// names, refuses the entry. An id the session already holds is
    /// [`SqliteError::EntryExists`].
    pub(crate) fn append(
        &mut self,
        thread: ThreadId,
        entries: &[&LogEntry],
    ) -> Result<Vec<Landed>, SqliteError> {
        let Self {
            tx,
            session,
            metadata,
            ..
        } = self;
        // The thread's end and its turn state move with the entry, and
        // the same statement checks that the thread takes it.
        let mut file = tx.prepare_cached(
            "UPDATE threads SET last_seq = COALESCE(?3, last_seq),
                 turn = COALESCE(?4, turn)
             WHERE id = ?1 AND session = ?2 AND kind = ?5 AND agent IS ?6
               AND (?3 IS NOT NULL OR parent IS NULL)",
        )?;
        let mut retire_pending =
            tx.prepare_cached("DELETE FROM pending WHERE thread = ?1 AND id = ?2")?;
        let mut insert_entry = tx.prepare_cached(INSERT_ENTRY)?;
        let mut landed = Vec::with_capacity(entries.len());
        for entry in entries {
            let text = serde_json::to_string(entry)?;
            let seq = next_publication(metadata, entry)?;
            let at = advance(tx, thread, self.updated_at)?;
            let ends = threads::ends_thread(entry.thread, seq);
            let turn = ends.then(|| crate::turn::after(entry)).flatten();
            let kind = match entry.thread {
                ThreadKind::Sub => "sub",
                ThreadKind::Main | ThreadKind::Meta => "main",
            };
            let agent = entry.agent_id.map(limit_integer).transpose()?;
            let filed = file.execute(params![
                thread,
                *session,
                ends.then_some(at),
                turn.map(crate::TurnState::stored),
                kind,
                agent
            ])?;
            if filed != 1 {
                return Err(SqliteError::Invalid(format!(
                    "thread {thread} of session {:?} does not take entry {:?}",
                    metadata.id, entry.id
                )));
            }
            // Delivering a pending row is appending the entry that carries its id.
            retire_pending.execute(params![thread, entry.id])?;
            let row = params![at, thread, entry.id, row_type(entry)?, text];
            insert(&mut insert_entry, row, metadata, entry)?;
            metadata.last_seq = seq;
            self.changes.get_mut().entries.push((
                thread,
                u64::try_from(at).expect("positive Main clock"),
                seq,
            ));
            landed.push(Landed { seq, turn });
        }
        self.appended |= !entries.is_empty();
        Ok(landed)
    }

    /// Refuse a second end record for the run that is `thread`, as
    /// [`SqliteError::RunEnded`]. For the write that is about to append
    /// one, so the check and the append are one transaction.
    pub(crate) fn expect_open_run(&self, thread: ThreadId) -> Result<(), SqliteError> {
        let mut ended = self.tx.prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM entries WHERE thread = ?1 AND type = 'sub_agent_end')",
        )?;
        match ended.query_row([thread], |row| row.get(0))? {
            true => Err(SqliteError::RunEnded { thread }),
            false => Ok(()),
        }
    }

    /// Save `row` as pending work of `owner` (see
    /// [`SqliteStore::save_pending`]).
    pub(crate) fn save_pending(
        &self,
        owner: (AgentId, ThreadId),
        row: &PendingRow,
    ) -> Result<Option<ThreadId>, SqliteError> {
        insert_pending(&self.tx, self.session, owner, row)
    }

    /// Commit everything the write did. Returns the session as it is
    /// stored now.
    pub(crate) fn commit(mut self) -> Result<SessionMetadata, SqliteError> {
        if self.appended {
            // Match the microsecond precision stored by `timestamp`.
            self.metadata.updated_at = chrono::SubsecRound::trunc_subsecs(self.updated_at, 6);
        } else {
            self.metadata.updated_at = self.tx.query_row(
                "SELECT updated_at FROM session_activity WHERE id = ?1",
                [self.session],
                |row| time_column(row, 0),
            )?;
        }
        self.tx.commit()?;
        self.timeline
            .commit(self.session, self.changes.into_inner());
        Ok(self.metadata)
    }
}

const INSERT_ENTRY: &str = "INSERT INTO entries (seq, thread, entry_id, type, entry)
     VALUES (?1, ?2, ?3, ?4, ?5)";

/// Number a main thread and its owned agents together. Publication positions
/// merge live, inherited transcripts without making them part of this clock.
fn advance(
    connection: &Connection,
    thread: ThreadId,
    updated_at: DateTime<Utc>,
) -> Result<i64, SqliteError> {
    connection
        .prepare_cached("UPDATE threads SET updated_at = ?2 WHERE id = ?1")?
        .execute(params![thread, timestamp(updated_at)])?;
    Ok(connection
        .prepare_cached(
            "WITH RECURSIVE path(id, parent, kind) AS (
           SELECT id, parent, kind FROM threads WHERE id = ?1
           UNION ALL SELECT t.id, t.parent, t.kind FROM threads t JOIN path p ON p.parent = t.id
           WHERE p.kind = 'sub'
         )
         UPDATE threads SET clock = clock + 1
         WHERE id = (SELECT id FROM path WHERE kind = 'main' OR parent IS NULL)
         RETURNING clock",
        )?
        .query_row([thread], |row| row.get(0))?)
}

/// The cursor an entry will have if this transaction commits.
fn next_publication(metadata: &SessionMetadata, entry: &LogEntry) -> Result<u64, SqliteError> {
    if entry.id.is_empty() {
        return Err(SqliteError::Invalid("empty entry identity".into()));
    }
    let next = metadata.last_seq.checked_add(1);
    next.ok_or_else(|| SqliteError::Invalid("position exceeds SQLite range".into()))
}

/// Insert one row of `entries`. An id the session holds is
/// [`SqliteError::EntryExists`].
fn insert(
    statement: &mut rusqlite::CachedStatement<'_>,
    row: impl rusqlite::Params,
    metadata: &SessionMetadata,
    entry: &LogEntry,
) -> Result<(), SqliteError> {
    match statement.execute(row) {
        Ok(_) => Ok(()),
        Err(rusqlite::Error::SqliteFailure(error, detail))
            if error.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE
                || detail.as_deref() == Some("duplicate entry identity") =>
        {
            Err(SqliteError::EntryExists {
                session_id: metadata.id.clone(),
                entry_id: entry.id.clone(),
            })
        }
        Err(error) => Err(error.into()),
    }
}

enum Landing {
    /// It becomes the last entry of a thread that exists.
    Continues(ThreadId),
    /// A meta entry, filed in the first thread without becoming its
    /// last entry: the next entry can still continue the entry before.
    Beside(ThreadId),
    /// It starts its thread, which continues from the entry `from` names
    /// by thread and position. `None` for the thread that starts the
    /// session.
    Starts { from: Option<(ThreadId, u64)> },
}

/// Where the entry an entry continues from sits.
struct Parent {
    seq: u64,
    thread: ThreadId,
    owner: AgentId,
    /// The position of its thread's last entry.
    thread_end: u64,
}

/// Decide where an imported `entry` goes, inside the import's
/// transaction. A legacy file names no threads, so its import derives
/// them from the parent links. No live write does.
///
/// `first` says the session holds no entry yet. Only then may an entry
/// name no parent, and it starts the session's first thread. Every
/// other entry names an entry of the session.
///
/// A meta entry is filed beside the entries of the first thread.
/// Any other entry continues its parent's thread when that has the
/// entry's owner and the parent is its last entry. Otherwise it starts
/// a thread that continues from the parent: a branch or a sub-agent's
/// run.
///
/// The system prompt stays the first thread's last entry until a
/// entry follows it, whatever meta entries are filed beside it. So the
/// first entry after the prompt continues the first thread, and a
/// later one that starts over at the prompt is a branch.
fn place(
    connection: &Connection,
    session: i64,
    entry: &LogEntry,
    first: bool,
) -> Result<Landing, SqliteError> {
    let refuse = |reason: &str| SqliteError::Invalid(format!("entry {:?} {reason}", entry.id));
    if (entry.thread == ThreadKind::Sub) != entry.agent_id.is_some() {
        return Err(refuse("has inconsistent thread and agent"));
    }
    let owner = threads::owner_of(entry);
    let parent = match &entry.parent_id {
        None if first => None,
        None => return Err(refuse("must be the first root or have an earlier parent")),
        Some(parent) => {
            let mut find = connection.prepare_cached(
                "SELECT e.seq, th.id, th.agent, th.last_seq
                 FROM entries e JOIN threads th ON th.id = e.thread
                 WHERE th.session = ?1 AND e.entry_id = ?2",
            )?;
            let found = find.query_row(params![session, parent], |row| {
                let agent: Option<i64> = row.get(2)?;
                let owner = match agent {
                    Some(agent) => AgentId::Sub(usize::try_from(agent).unwrap_or(usize::MAX)),
                    None => AgentId::Main,
                };
                Ok(Parent {
                    seq: unsigned_column(row, 0)?,
                    thread: row.get(1)?,
                    owner,
                    thread_end: unsigned_column(row, 3)?,
                })
            });
            let found = found.optional()?;
            Some(found.ok_or_else(|| refuse("must be the first root or have an earlier parent"))?)
        }
    };
    if entry.thread == ThreadKind::Meta && !first {
        let mut root = connection.prepare_cached(
            "SELECT (SELECT id FROM threads WHERE session = ?1 ORDER BY ordinal LIMIT 1)",
        )?;
        let root: Option<ThreadId> = root.query_row([session], |row| row.get(0))?;
        let root = root.ok_or_else(|| refuse("is in a session without a thread"))?;
        return Ok(Landing::Beside(root));
    }
    Ok(match parent {
        Some(parent) if parent.owner == owner && parent.thread_end == parent.seq => {
            Landing::Continues(parent.thread)
        }
        parent => Landing::Starts {
            from: parent.map(|parent| (parent.thread, parent.seq)),
        },
    })
}

/// File the `entries` of an import, whose stored forms are `stored`, in
/// the new session `session`, inside the import's transaction: a failure
/// rolls back all of it. An import files a session nobody is working on,
/// so every thread is left idle.
fn import_entries(
    connection: &Connection,
    session: i64,
    session_id: &str,
    entries: &[&LogEntry],
    stored: &[String],
    updated_at: DateTime<Utc>,
) -> Result<(), SqliteError> {
    let metadata = SessionMetadata {
        id: session_id.to_owned(),
        last_seq: 0,
        updated_at,
    };
    // Compiled once for the import, which may be tens of thousands of
    // entries long.
    let mut start_thread = connection.prepare_cached(
        "INSERT INTO threads (id, ordinal, session, kind, agent, parent, forked_at, last_seq)
         VALUES (?6, (SELECT COALESCE(MAX(ordinal),0)+1 FROM threads WHERE session=?1), ?1, ?2, ?3, ?4, ?5, 0)",
    )?;
    // The next entry is filed by where this one's thread ends, so the
    // end moves with each entry.
    let mut continue_thread =
        connection.prepare_cached("UPDATE threads SET last_seq = ?2 WHERE id = ?1")?;
    let mut insert_entry = connection.prepare_cached(INSERT_ENTRY)?;
    for (position, (entry, text)) in (1_u64..).zip(entries.iter().zip(stored)) {
        if entry.id.is_empty() {
            return Err(SqliteError::Invalid("empty entry identity".into()));
        }
        let thread = match place(connection, session, entry, position == 1)? {
            Landing::Continues(thread) | Landing::Beside(thread) => thread,
            Landing::Starts { from } => {
                let (kind, agent) = thread_kind(threads::owner_of(entry));
                let agent = agent.map(limit_integer).transpose()?;
                let forked_at = from.map(|(_, at)| integer(at)).transpose()?;
                let parent = from.map(|(thread, _)| thread);
                let id = ThreadId::now_v7();
                start_thread.execute(params![session, kind, agent, parent, forked_at, id])?;
                id
            }
        };
        let seq = advance(connection, thread, updated_at)?;
        let row = params![seq, thread, entry.id, row_type(entry)?, text];
        insert(&mut insert_entry, row, &metadata, entry)?;
        if threads::ends_thread(entry.thread, position) {
            continue_thread.execute(params![thread, seq])?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log::LogEntryKind;
    use aj_agent::message::AgentMessage;

    /// A commit survives a process crash without a sync per commit.
    #[test]
    fn a_writer_syncs_at_checkpoints() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open_project(&dir.path().join("s.sqlite3"), "p").unwrap();
        let pragma = |name| -> String {
            let sql = format!("PRAGMA {name}");
            let value: rusqlite::types::Value = store
                .connection
                .query_row(&sql, [], |row| row.get(0))
                .unwrap();
            format!("{value:?}")
        };
        assert_eq!(pragma("journal_mode"), "Text(\"wal\")");
        assert_eq!(pragma("synchronous"), "Integer(1)");
    }

    fn time() -> DateTime<Utc> {
        "2026-11-09T12:34:56Z".parse().unwrap()
    }

    fn plain(id: &str, parent: Option<&str>) -> LogEntry {
        LogEntry {
            id: id.into(),
            parent_id: parent.map(str::to_owned),
            timestamp: Some(time()),
            thread: ThreadKind::Main,
            agent_id: None,
            entry: LogEntryKind::Message {
                message: AgentMessage::internal_context(format!("record {id}")),
            },
        }
    }

    /// Create session `s` with `first` as its only entry. Returns the
    /// thread it started.
    fn create(store: &mut SqliteStore, first: &LogEntry) -> ThreadId {
        let none = SessionAnnotations::default();
        store
            .import_session("s", &[first], time(), &none, None)
            .unwrap();
        filed_under(store, "s")[0]
    }

    /// Append `entries` to `thread` of session `s`, in one write.
    fn append(
        store: &SqliteStore,
        thread: ThreadId,
        entries: &[&LogEntry],
    ) -> Result<Vec<Landed>, SqliteError> {
        let mut write = store.begin("s", time())?;
        let landed = write.append(thread, entries)?;
        write.commit()?;
        Ok(landed)
    }

    fn ids(store: &SqliteStore, session: &str) -> Vec<String> {
        let entries = store.full_entries(session).unwrap();
        entries.into_iter().map(|e| e.id).collect()
    }

    fn open(dir: &Path, project: &str) -> SqliteStore {
        SqliteStore::open_project(&dir.join("sessions.sqlite3"), project).unwrap()
    }

    #[test]
    fn forks_number_work_independently_while_live_child_history_keeps_publishing() {
        let mut store = SqliteStore::in_memory("p").unwrap();
        let main = create(&mut store, &plain("root", None));
        store
            .connection
            .execute_batch(
                "CREATE TRIGGER no_session_write BEFORE UPDATE ON sessions
            BEGIN SELECT RAISE(ABORT, 'writing work touched session metadata'); END;",
            )
            .unwrap();
        let mut write = store.begin("s", time()).unwrap();
        let sub = write.start_run(1, main, 1).unwrap();
        write
            .append(
                sub,
                &[&owned("start", Some("root"), ThreadKind::Sub, Some(1))],
            )
            .unwrap();
        let fork = write.fork(main, 1).unwrap();
        write.append(fork, &[&plain("fork", Some("root"))]).unwrap();
        write
            .append(
                sub,
                &[&owned("result", Some("start"), ThreadKind::Sub, Some(1))],
            )
            .unwrap();
        write
            .append(main, &[&plain("answer", Some("root"))])
            .unwrap();
        write.commit().unwrap();
        let mut query = store
            .connection
            .prepare("SELECT thread, seq FROM entries ORDER BY entry_id")
            .unwrap();
        let addresses = query
            .query_map([], |r| Ok((r.get::<_, ThreadId>(0)?, r.get::<_, i64>(1)?)))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(
            addresses,
            [(main, 4), (fork, 1), (sub, 3), (main, 1), (sub, 2)]
        );
        assert_eq!(
            ids(&store, "s"),
            ["root", "start", "fork", "result", "answer"]
        );
    }

    #[test]
    fn reopening_a_reader_projects_fresh_streams_and_metadata_after_its_parent() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path(), "p");
        let records = [
            plain("root", None),
            plain("a", Some("root")),
            plain("fork", Some("root")),
            owned("meta", Some("fork"), ThreadKind::Meta, None),
        ];
        let refs = records.iter().collect::<Vec<_>>();
        store
            .import_session("s", &refs, time(), &SessionAnnotations::default(), None)
            .unwrap();
        let data = store.export_interchange("s").unwrap();
        let names = data
            .entries
            .iter()
            .map(|r| r.entry.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(names, ["root", "a", "fork", "meta"]);
        let reader =
            SqliteStore::open_project_read_only(&dir.path().join("sessions.sqlite3"), "p").unwrap();
        assert_eq!(reader.full_entries("s").unwrap().len(), 4);
        let fork = store.threads("s").unwrap()[1].id;
        append(&store, fork, &[&plain("more", Some("fork"))]).unwrap();
        assert_eq!(reader.full_entries("s").unwrap().len(), 5);
    }

    #[test]
    fn legacy_migration_remembers_old_session_names_and_rolls_back_failed_imports() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.sqlite3");
        let db = Connection::open(&path).unwrap();
        let previous = &MIGRATIONS[..10];
        for (_, sql) in previous {
            db.execute_batch(sql).unwrap();
        }
        db.pragma_update(None, "user_version", 10).unwrap();
        db.pragma_update(None, "application_id", fingerprint(previous))
            .unwrap();
        db.execute_batch("INSERT INTO sessions(id,project,name,created_at) VALUES (1,'p','s','2026-01-01T00:00:00Z')").unwrap();
        assert!(SqliteStore::migration_seen(&path, "p", "s").unwrap());
        assert_eq!(
            pending_migrations(&db).unwrap().len(),
            MIGRATIONS.len() - 10
        );
        drop(db);
        let mut store = SqliteStore::open_project(&path, "p").unwrap();
        store
            .connection
            .execute("DELETE FROM sessions WHERE id=1", [])
            .unwrap();
        assert!(SqliteStore::migration_seen(&path, "p", "s").unwrap());
        assert!(!SqliteStore::migration_seen(&path, "another", "s").unwrap());

        let bad = plain("bad", Some("missing"));
        let none = SessionAnnotations::default();
        assert!(
            store
                .import_session("target", &[&bad], time(), &none, Some("file"))
                .is_err()
        );
        assert!(!SqliteStore::migration_seen(&path, "p", "file").unwrap());
        store
            .import_session(
                "target",
                &[&plain("root", None)],
                time(),
                &none,
                Some("file"),
            )
            .unwrap();
        assert!(SqliteStore::migration_seen(&path, "p", "file").unwrap());
        assert!(!store.contains_session("file").unwrap());
    }

    #[test]
    fn upgrading_session_ids_preserves_time_ownership_and_migration_records() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.sqlite3");
        let store = open(dir.path(), "p");
        let original = "2026-03-05-15-33-27-012_2";
        let stable = uuid::Uuid::now_v7().to_string();
        for id in [original, &stable] {
            store.connection.execute(
                "INSERT INTO sessions(id,project,name,archived,created_at) VALUES ((SELECT id FROM next_session),'p',?1,1,?2)",
                params![id,timestamp(time())],
            ).unwrap();
        }
        let other = SqliteStore::open_project(&path, "q").unwrap();
        other.connection.execute("INSERT INTO sessions(id,project,name,created_at) VALUES ((SELECT id FROM next_session),'q',?1,?2)",params![original,timestamp(time())]).unwrap();
        drop(other);
        let mut write = store.begin(original, time()).unwrap();
        let root = write.root().unwrap();
        write.append(root, &[&plain("entry", None)]).unwrap();
        write.commit().unwrap();
        let before = &MIGRATIONS[..12];
        store
            .connection
            .pragma_update(None, "user_version", 12)
            .unwrap();
        store
            .connection
            .pragma_update(None, "application_id", fingerprint(before))
            .unwrap();
        // A failure after the migration receipts are written must not leave
        // either the new names or the receipts committed on their own.
        store
            .connection
            .execute_batch(
                "CREATE TRIGGER fail_rename BEFORE UPDATE OF name ON sessions
            BEGIN SELECT RAISE(ABORT, 'rename failed'); END;",
            )
            .unwrap();
        drop(store);
        assert!(
            SqliteStore::open_project(&path, "p")
                .err()
                .expect("migration must fail")
                .to_string()
                .contains("rename failed")
        );
        let db = Connection::open(&path).unwrap();
        assert_eq!(
            pending_migrations(&db).unwrap().len(),
            MIGRATIONS.len() - 12
        );
        assert!(session_row(&db, "p", original).unwrap().is_some());
        assert_eq!(
            db.query_row("SELECT COUNT(*) FROM legacy_imports", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
        db.execute_batch("DROP TRIGGER fail_rename").unwrap();
        drop(db);

        let store = open(dir.path(), "p");
        assert!(!store.contains_session(original).unwrap());
        assert!(store.contains_session(&stable).unwrap());
        let id = store
            .list_sessions()
            .unwrap()
            .into_iter()
            .map(|(m, _)| m.id)
            .find(|id| id != &stable)
            .unwrap();
        assert_eq!(uuid::Uuid::parse_str(&id).unwrap().get_version_num(), 7);
        assert_eq!(
            crate::session_created_at(&id),
            crate::session_created_at(original)
        );
        assert_eq!(store.user_threads(&id).unwrap().unwrap(), [root]);
        assert!(store.annotations(&id).unwrap().archived);
        assert_eq!(store.full_entries(&id).unwrap()[0].id, "entry");
        assert!(SqliteStore::migration_seen(&path, "p", original).unwrap());
        let other = SqliteStore::open_project(&path, "q").unwrap();
        assert_ne!(other.list_sessions().unwrap()[0].0.id, id);
        drop(store);
        assert!(open(dir.path(), "p").contains_session(&id).unwrap());
    }

    #[test]
    fn migration_translates_a_fork_in_a_fork_and_an_empty_tip() {
        let mut db = Connection::open_in_memory().unwrap();
        let previous = &MIGRATIONS[..9];
        for (_, sql) in previous {
            db.execute_batch(sql).unwrap();
        }
        db.pragma_update(None, "user_version", 9).unwrap();
        db.pragma_update(None, "application_id", fingerprint(previous))
            .unwrap();
        db.execute_batch("INSERT INTO sessions(id,project,name,created_at) VALUES (1,'p','s','2026-01-01T00:00:00Z');
          INSERT INTO threads(id,session,kind,parent,forked_at,last_seq,clock,published) VALUES
          (1,1,'main',NULL,NULL,3,2,3),(2,1,'main',1,1,4,2,4),(3,1,'main',2,4,4,0,0);
          INSERT INTO entries(thread,seq,position,entry_id,type,entry) VALUES
          (1,1,1,'root','user','{}'),(2,1,2,'fork','user','{}'),(1,2,3,'more','user','{}'),(2,2,4,'tip','user','{}');").unwrap();
        migrate(&mut db).unwrap();
        let anchor: (i64, i64) = db
            .query_row(
                "SELECT forked_at,last_seq FROM threads WHERE ordinal=3",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(anchor, (2, 0));
        assert_eq!(
            db.query_row("SELECT last_seq FROM threads WHERE ordinal=1", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap(),
            2
        );
        assert!(db.prepare("SELECT position FROM entries").is_err());
        assert!(db.prepare("SELECT published FROM threads").is_err());
    }

    #[test]
    fn projects_sharing_a_database_keep_identical_session_ids_apart() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = open(dir.path(), "a");
        let mut b = open(dir.path(), "b");
        create(&mut a, &plain("root", None));
        let thread = create(&mut b, &plain("other", None));
        let tail = plain("tail", Some("other"));
        append(&b, thread, &[&tail]).unwrap();
        b.set_tag("s", Some("label")).unwrap();

        assert_eq!(ids(&a, "s"), ["root"]);
        assert_eq!(ids(&b, "s"), ["other", "tail"]);
        assert_eq!(a.list_sessions().unwrap().len(), 1);
        assert_eq!(a.annotations("s").unwrap(), SessionAnnotations::default());
        assert_eq!(a.project_ids().unwrap(), ["a", "b"]);
    }

    #[test]
    fn a_refused_or_failed_write_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path(), "p");
        let main = create(&mut store, &plain("root", None));
        let before = store.session_metadata("s").unwrap();
        let later = time() + chrono::Duration::seconds(1);
        let good = plain("good", Some("root"));
        let again = plain("root", Some("good"));
        let none = SessionAnnotations::default();
        store
            .import_session("other", &[&plain("theirs", None)], time(), &none, None)
            .unwrap();
        let theirs = filed_under(&store, "other")[0];
        let agent_on_main = owned("mixed", Some("root"), ThreadKind::Main, Some(1));
        let sub_without_agent = owned("mixed", Some("root"), ThreadKind::Sub, None);
        let sub = owned("sub", Some("root"), ThreadKind::Sub, Some(1));
        let meta = owned("meta", Some("root"), ThreadKind::Meta, None);

        type Refused = fn(&SqliteError) -> bool;
        let exists: Refused = |e| matches!(e, SqliteError::EntryExists { .. });
        let invalid: Refused = |e| matches!(e, SqliteError::Invalid(_));
        // A reused identity, another session's thread, an entry whose
        // agent contradicts its thread or is not the thread's, a fork
        // point the thread does not hold, and a meta entry beside a
        // thread that is not the first. What a write did before it was
        // refused is rolled back with it.
        type Attempt<'a> = Box<dyn Fn(&mut Write<'_>) -> Result<(), SqliteError> + 'a>;
        let appends = |thread: ThreadId, batch: Vec<&'static str>| -> Attempt<'_> {
            let all = [&good, &again, &agent_on_main, &sub_without_agent, &sub];
            let named = move |id: &str| {
                let found = all.iter().position(|entry| entry.id == id);
                all[found.expect("a named entry")]
            };
            Box::new(move |write| {
                let batch: Vec<&LogEntry> = batch.iter().map(|id| named(id)).collect();
                write.append(thread, &batch).map(|_| ())
            })
        };
        let attempts: Vec<(Attempt<'_>, Refused)> = vec![
            (appends(main, vec!["good", "root"]), exists),
            (appends(theirs, vec!["good"]), invalid),
            (appends(main, vec!["good", "sub"]), invalid),
            (
                Box::new(|write| write.append(main, &[&agent_on_main]).map(|_| ())),
                invalid,
            ),
            (
                Box::new(|write| write.append(main, &[&sub_without_agent]).map(|_| ())),
                invalid,
            ),
            (Box::new(|write| write.fork(main, 2).map(|_| ())), invalid),
            (Box::new(|write| write.fork(theirs, 1).map(|_| ())), invalid),
            (
                Box::new(|write| write.start_run(1, main, 0).map(|_| ())),
                invalid,
            ),
            (
                Box::new(|write| {
                    let fork = write.fork(main, 1)?;
                    write.append(fork, &[&meta]).map(|_| ())
                }),
                invalid,
            ),
        ];
        for (attempt, expected) in attempts {
            let mut write = store.begin("s", later).unwrap();
            let refused = attempt(&mut write).unwrap_err();
            drop(write);
            assert!(expected(&refused), "{refused}");
            assert_eq!(store.session_metadata("s").unwrap(), before);
            assert_eq!(store.threads("s").unwrap().len(), 1);
            assert_eq!(ids(&store, "s"), ["root"]);
        }
        // A session that is not stored takes no write, and one that is
        // stored is not created again.
        assert!(matches!(
            store.begin("absent", later),
            Err(SqliteError::SessionNotFound(_))
        ));
        assert!(matches!(
            store.begin_session("s", &none, later),
            Err(SqliteError::SessionExists(_))
        ));

        // A storage failure on the last statement rolls the inserted
        // entries and the thread the write started back.
        store
            .connection
            .execute_batch(
                "CREATE TRIGGER fail AFTER INSERT ON entries WHEN new.entry_id = 'sub'
                 BEGIN SELECT RAISE(ABORT, 'injected'); END;",
            )
            .unwrap();
        let mut write = store.begin("s", later).unwrap();
        write.append(main, &[&good]).unwrap();
        let run = write.start_run(1, main, 1).unwrap();
        assert!(write.append(run, &[&sub]).is_err());
        drop(write);
        assert_eq!(store.session_metadata("s").unwrap(), before);
        assert_eq!(store.threads("s").unwrap().len(), 1);
        assert_eq!(ids(&store, "s"), ["root"]);
    }

    /// A write that finds the database locked for longer than the busy
    /// timeout is busy, and has changed nothing.
    #[test]
    fn a_write_another_connection_locks_out_is_busy_and_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path(), "p");
        let main = create(&mut store, &plain("root", None));
        store.set_busy_timeout(Duration::from_millis(5)).unwrap();
        let other = Connection::open(dir.path().join("sessions.sqlite3")).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();

        let next = plain("next", Some("root"));
        let pending = PendingRow {
            id: "q".into(),
            kind: "follow_up".into(),
            body: "later".into(),
        };
        let owner = (AgentId::Main, main);
        let none = SessionAnnotations::default();
        let refusals = [
            append(&store, main, &[&next]).err(),
            store.save_pending("s", owner, &pending).err(),
            store.delete_pending("s", owner.1, "q").err(),
            store.allocate_task("s", main).err(),
            store.set_turn("s", main, crate::TurnState::Working).err(),
            store.begin_session("new", &none, time()).err(),
        ];
        for refused in refusals {
            let refused = refused.expect("a locked database takes no write");
            assert!(refused.is_busy(), "{refused}");
        }
        other.execute_batch("COMMIT").unwrap();

        assert_eq!(ids(&store, "s"), ["root"]);
        assert_eq!(store.turn("s", main).unwrap(), crate::TurnState::Idle);
        assert_eq!(store.last_task("s", main).unwrap(), 0);
        assert!(!store.contains_session("new").unwrap());
        // The same writes land once the lock is gone.
        append(&store, main, &[&next]).unwrap();
        assert_eq!(ids(&store, "s"), ["root", "next"]);
    }

    #[test]
    fn reopening_reads_committed_entries_metadata_and_pages() {
        let dir = tempfile::tempdir().unwrap();
        let written = {
            let mut store = open(dir.path(), "p");
            let thread = create(&mut store, &plain("a", None));
            let (b, c) = (plain("b", Some("a")), plain("c", Some("b")));
            let mut write = store
                .begin("s", time() + chrono::Duration::nanoseconds(123_456_789))
                .unwrap();
            write.append(thread, &[&b, &c]).unwrap();
            write.commit().unwrap()
        };
        let store =
            SqliteStore::open_project_read_only(&dir.path().join("sessions.sqlite3"), "p").unwrap();
        assert_eq!(store.session_metadata("s").unwrap(), Some(written.clone()));
        assert_eq!(written.last_seq, 3);
        assert_eq!(ids(&store, "s"), ["a", "b", "c"]);
        let page = store.entries_at("s", &[2]).unwrap();
        assert_eq!((page.len(), page[0].id.as_str()), (1, "b"));
        // The size is the entries' own, whatever the database allocates.
        let bytes: usize = store
            .full_entries("s")
            .unwrap()
            .iter()
            .map(|entry| serde_json::to_string(entry).unwrap().len())
            .sum();
        assert_eq!(
            store.entry_bytes("s").unwrap(),
            u64::try_from(bytes).unwrap()
        );
    }

    #[test]
    fn annotations_belong_to_a_stored_session_and_read_only_handles_refuse_writes() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path(), "p");
        // A session that is not stored has no row to carry a label.
        assert!(matches!(
            store.set_tag("s", Some("label")),
            Err(SqliteError::SessionNotFound(_))
        ));
        assert!(matches!(
            store.set_archived("s", true),
            Err(SqliteError::SessionNotFound(_))
        ));
        assert!(!store.contains_session("s").unwrap());
        assert_eq!(
            store.annotations("s").unwrap(),
            SessionAnnotations::default()
        );

        // The session is created with the ones its writer held for it.
        let expected = SessionAnnotations {
            tag: Some("label".into()),
            archived: true,
        };
        let root = plain("root", None);
        let unnormalized = SessionAnnotations {
            tag: Some(" not normalized ".into()),
            archived: false,
        };
        let batch = [&root];
        assert!(
            store
                .import_session("s", &batch, time(), &unnormalized, None)
                .is_err()
        );
        assert!(store.begin_session("s", &unnormalized, time()).is_err());
        assert!(!store.contains_session("s").unwrap());
        let mut write = store.begin_session("s", &expected, time()).unwrap();
        let thread = write.root().unwrap();
        write.append(thread, &batch).unwrap();
        write.commit().unwrap();
        assert_eq!(store.annotations("s").unwrap(), expected);
        assert!(store.set_tag("s", Some(" not normalized ")).is_err());

        let reader =
            SqliteStore::open_project_read_only(&dir.path().join("sessions.sqlite3"), "p").unwrap();
        assert!(matches!(
            reader.set_archived("s", false),
            Err(SqliteError::ReadOnly)
        ));
        assert_eq!(reader.annotations("s").unwrap(), expected);
    }

    #[test]
    fn branch_annotations_are_isolated_and_empty_branches_are_listed() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path(), "p");
        let main = create(&mut store, &plain("root", None));
        store.set_tag("s", Some("session group")).unwrap();
        let write = store.begin("s", time()).unwrap();
        let branch = write.fork(main, 1).unwrap();
        write.set_branch_tag(branch, Some("alternative")).unwrap();
        write.set_branch_archived(branch, true).unwrap();
        let child = write.start_run(1, main, 1).unwrap();
        write.commit().unwrap();
        let original_metadata = store.session_metadata("s").unwrap();
        let branches = store.branches("s").unwrap();
        assert_eq!(branches.len(), 2, "children are not sidebar branches");
        assert_eq!(branches[0].id, main);
        assert_eq!(branches[0].tag.as_deref(), Some("session group"));
        assert!(!branches[0].archived);
        assert_eq!(branches[1].id, branch);
        assert_eq!(branches[1].parent, Some((main, 1)));
        assert_eq!(branches[1].head.as_deref(), Some("root"));
        assert_eq!(branches[1].tag.as_deref(), Some("alternative"));
        assert!(branches[1].archived);
        assert_eq!(branches[1].last_activity, time());
        assert_eq!(branches[1].last_seq, 0);
        assert_eq!(ids(&store, "s"), ["root"], "naming adds no entry");

        store.set_branch_tag("s", main, Some("original")).unwrap();
        store.set_branch_tag("s", branch, None).unwrap();
        store.set_branch_archived("s", branch, false).unwrap();
        assert_eq!(store.session_metadata("s").unwrap(), original_metadata);
        assert_eq!(
            store.annotations("s").unwrap().tag.as_deref(),
            Some("original")
        );
        let after = store.branches("s").unwrap();
        assert_eq!(after[0].tag.as_deref(), Some("original"));
        assert_eq!(after[1].tag, None);
        assert!(!after[1].archived);

        store
            .import_session(
                "other",
                &[&plain("other-root", None)],
                time(),
                &Default::default(),
                None,
            )
            .unwrap();
        for invalid in [child, ThreadId::nil()] {
            assert!(store.branch_annotations("s", invalid).is_err());
            assert!(store.set_branch_tag("s", invalid, Some("wrong")).is_err());
            assert!(store.set_branch_archived("s", invalid, true).is_err());
        }
        assert!(
            store
                .set_branch_tag("other", main, Some("wrong session"))
                .is_err()
        );
        assert!(store.branch_annotations("other", main).is_err());
        assert!(store.set_branch_archived("other", main, true).is_err());
        assert!(
            store
                .set_branch_tag("s", main, Some(" not normalized "))
                .is_err()
        );
        assert_eq!(store.branches("s").unwrap(), after);

        let reader =
            SqliteStore::open_project_read_only(&dir.path().join("sessions.sqlite3"), "p").unwrap();
        assert_eq!(reader.branches("s").unwrap(), after);
        assert!(matches!(
            reader.set_branch_tag("s", main, None),
            Err(SqliteError::ReadOnly)
        ));
        assert!(matches!(
            reader.set_branch_archived("s", main, true),
            Err(SqliteError::ReadOnly)
        ));
    }

    #[test]
    fn branch_activity_includes_owned_children_without_moving_the_main_head() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path(), "p");
        let main = create(&mut store, &plain("root", None));
        let write = store.begin("s", time()).unwrap();
        let sibling = write.fork(main, 1).unwrap();
        let child = write.start_run(1, main, 1).unwrap();
        write.commit().unwrap();
        let mut report = plain("child-output", Some("root"));
        report.thread = ThreadKind::Sub;
        report.agent_id = Some(1);
        report.timestamp = Some(time() + chrono::Duration::seconds(1));
        append(&store, child, &[&report]).unwrap();
        let rows = store.branches("s").unwrap();
        let owner = rows.iter().find(|row| row.id == main).unwrap();
        let sibling = rows.iter().find(|row| row.id == sibling).unwrap();
        assert_eq!(owner.head.as_deref(), Some("root"));
        assert_eq!(owner.last_seq, 2);
        assert_eq!(owner.last_activity, report.timestamp.unwrap());
        assert_eq!(sibling.last_seq, 0);
        assert_eq!(sibling.last_activity, time());
    }

    #[test]
    fn branch_creation_and_annotations_commit_or_roll_back_together() {
        let store = SqliteStore::in_memory("p").unwrap();
        let write = store
            .begin_session("s", &Default::default(), time())
            .unwrap();
        let root = write.root().unwrap();
        write
            .set_branch_tag(root, Some("named without a prompt"))
            .unwrap();
        write.commit().unwrap();
        let branches = store.branches("s").unwrap();
        assert_eq!(branches.len(), 1);
        assert_eq!(branches[0].id, root);
        assert_eq!(branches[0].tag.as_deref(), Some("named without a prompt"));
        assert_eq!(branches[0].head, None);
        assert_eq!(branches[0].last_seq, 0);
        assert_eq!(branches[0].last_activity, time());
        assert!(store.full_entries("s").unwrap().is_empty());

        let mut write = store.begin("s", time()).unwrap();
        write.append(root, &[&plain("root", None)]).unwrap();
        write.commit().unwrap();
        let before = store.branches("s").unwrap();
        let write = store.begin("s", time()).unwrap();
        let fork = write.fork(root, 1).unwrap();
        assert!(write.set_branch_tag(fork, Some("\ninvalid\n")).is_err());
        drop(write);
        assert_eq!(store.branches("s").unwrap(), before);
        assert_eq!(store.threads("s").unwrap().len(), 1);
    }

    #[test]
    fn branch_listing_does_not_follow_sibling_activity_or_write() {
        let dir = tempfile::tempdir().unwrap();
        let persistence = crate::ProjectSessions::for_project(
            dir.path().join("sessions.sqlite3"),
            dir.path().join("legacy"),
            "p".into(),
        );
        assert!(persistence.branches("s").unwrap().is_empty());
        assert!(!persistence.sqlite_path().exists());
        let mut store = open(dir.path(), "p");
        let mut root = plain("root", None);
        root.timestamp = None;
        let main = create(&mut store, &root);
        let write = store.begin("s", time()).unwrap();
        let fork = write.fork(main, 1).unwrap();
        write.set_branch_tag(fork, Some("fork")).unwrap();
        write.commit().unwrap();
        let original = persistence.branches("s").unwrap()[0].clone();
        assert_eq!(original.last_activity, DateTime::<Utc>::UNIX_EPOCH);
        let mut later = plain("later", Some("root"));
        later.timestamp = Some(time() + chrono::Duration::hours(1));
        append(&store, fork, &[&later]).unwrap();
        let before = std::fs::read(persistence.sqlite_path()).unwrap();
        let metadata = store.session_metadata("s").unwrap();
        let branches = persistence.branches("s").unwrap();
        assert_eq!(
            persistence.read_branch_tag("s", fork).unwrap().as_deref(),
            Some("fork")
        );
        assert!(!persistence.read_branch_archived("s", fork).unwrap());
        assert_eq!(branches[0], original);
        assert_eq!(branches[1].last_activity, later.timestamp.unwrap());
        assert_eq!(branches[1].head.as_deref(), Some("later"));
        assert_eq!(branches[1].last_seq, 1);
        assert_eq!(store.session_metadata("s").unwrap(), metadata);
        assert_eq!(std::fs::read(persistence.sqlite_path()).unwrap(), before);
        assert!(!persistence.sessions_dir().exists());
        assert!(persistence.branches("../bad").is_err());
    }

    #[test]
    fn user_threads_distinguishes_absence_from_a_missing_user_thread() {
        let dir = tempfile::tempdir().unwrap();
        let project = crate::ProjectSessions::for_project(
            dir.path().join("sessions.sqlite3"),
            dir.path().join("legacy"),
            "p".into(),
        );
        assert_eq!(project.user_threads("s").unwrap(), None);
        assert!(project.user_threads("../bad").is_err());
        assert!(!project.sqlite_path().exists());

        create(&mut open(dir.path(), "other"), &plain("root", None));
        let mut store = open(dir.path(), "p");
        assert_eq!(project.user_threads("s").unwrap(), None);
        store
            .import_session("broken", &[], time(), &SessionAnnotations::default(), None)
            .unwrap();
        assert_eq!(project.user_threads("broken").unwrap(), Some(vec![]));

        let first = create(&mut store, &plain("root", None));
        let write = store.begin("s", time()).unwrap();
        write.start_run(1, first, 1).unwrap();
        let fork = write.fork(first, 1).unwrap();
        write.set_branch_archived(first, true).unwrap();
        assert_eq!(project.user_threads("s").unwrap(), Some(vec![first]));
        write.commit().unwrap();
        assert_eq!(project.user_threads("s").unwrap(), Some(vec![first, fork]));
    }

    #[test]
    fn task_migration_preserves_running_commands_and_allocated_numbers() {
        let mut db = Connection::open_in_memory().unwrap();
        let prior = &MIGRATIONS[..7];
        for (_, sql) in prior {
            db.execute_batch(sql).unwrap();
        }
        db.pragma_update(None, "user_version", 7).unwrap();
        db.pragma_update(None, "application_id", fingerprint(prior))
            .unwrap();
        db.execute_batch(
            "INSERT INTO sessions(id, project, name, last_task, updated_at)
             VALUES (1, 'p', 's', 12, '2026-01-01T00:00:00Z');
             INSERT INTO threads(id, session, kind, last_seq) VALUES (1, 1, 'main', 0), (2, 1, 'main', 0);
             INSERT INTO tasks(session, id, thread, call_id, command, pid, process_start, output_path, exit_path, started_at)
             VALUES (1, 5, 2, 'call', 'make', 1234, 99, 'out', 'exit', '2026-01-01T00:00:00Z');"
        ).unwrap();
        migrate(&mut db).unwrap();
        let store = SqliteStore {
            connection: db,
            project_id: "p".into(),
            timeline: Timeline::default(),
            read_only: false,
        };
        let name = store.list_sessions().unwrap().remove(0).0.id;
        let threads = store.user_threads(&name).unwrap().unwrap();
        let (one, two) = (threads[0], threads[1]);
        assert!(store.tasks(&name, one).unwrap().is_empty());
        let tasks = store.tasks(&name, two).unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(
            (tasks[0].id, tasks[0].pid, tasks[0].call_id.as_str()),
            (5, 1234, "call")
        );
        assert_eq!(store.allocate_task(&name, one).unwrap(), 13);
        assert_eq!(store.allocate_task(&name, two).unwrap(), 13);
    }

    #[test]
    fn pending_migration_keeps_queue_order_and_thread_ownership() {
        let mut db = Connection::open_in_memory().unwrap();
        let previous = &MIGRATIONS[..6];
        for (_, sql) in previous {
            db.execute_batch(sql).unwrap();
        }
        db.pragma_update(None, "user_version", 6).unwrap();
        db.pragma_update(None, "application_id", fingerprint(previous))
            .unwrap();
        db.execute_batch(
            "INSERT INTO sessions(id, project, name, updated_at) VALUES (1, 'p', 's', '2026-01-01T00:00:00Z');
             INSERT INTO threads(id, session, kind, last_seq) VALUES (1, 1, 'main', 0), (2, 1, 'main', 0);
             INSERT INTO pending(session, id, thread, kind, body) VALUES
                (1, 'z', 1, 'follow_up', 'first'),
                (1, 'a', 1, 'steering', 'second'),
                (1, 'b', 2, 'follow_up', 'other');"
        ).unwrap();
        migrate(&mut db).unwrap();
        let store = SqliteStore {
            connection: db,
            project_id: "p".into(),
            timeline: Timeline::default(),
            read_only: false,
        };
        let name = store.list_sessions().unwrap().remove(0).0.id;
        let threads = store.user_threads(&name).unwrap().unwrap();
        let (one, two) = (threads[0], threads[1]);
        store.delete_pending(&name, two, "z").unwrap();
        let rows = store.pending(&name).unwrap();
        let queue: Vec<_> = rows
            .iter()
            .map(|(thread, row)| (*thread, row.body.as_str()))
            .collect();
        assert_eq!(queue, [(one, "first"), (one, "second"), (two, "other")]);
    }

    #[test]
    fn branch_annotation_migration_preserves_existing_threads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.sqlite3");
        let connection = Connection::open(&path).unwrap();
        let previous = &MIGRATIONS[..3];
        for (_, sql) in previous {
            connection.execute_batch(sql).unwrap();
        }
        connection
            .pragma_update(None, "user_version", i64::try_from(previous.len()).unwrap())
            .unwrap();
        connection
            .pragma_update(None, "application_id", fingerprint(previous))
            .unwrap();
        connection
            .execute(
                "INSERT INTO sessions (project, name, updated_at) VALUES ('p', 's', ?1)",
                [timestamp(time())],
            )
            .unwrap();
        let session = connection.last_insert_rowid();
        connection
            .execute(
                "INSERT INTO threads (session, kind, last_seq) VALUES (?1, 'main', 0)",
                [session],
            )
            .unwrap();
        drop(connection);
        let store = SqliteStore::open_project(&path, "p").unwrap();
        let name = store.list_sessions().unwrap().remove(0).0.id;
        let branches = store.branches(&name).unwrap();
        assert_eq!(branches.len(), 1);
        let main = branches[0].id;
        assert_eq!(main.get_version_num(), 7);
        assert_eq!(branches[0].tag, None);
        assert!(!branches[0].archived);
        assert_eq!(branches[0].head, None);
        store.set_branch_tag(&name, main, Some("migrated")).unwrap();
        assert_eq!(
            store.branches(&name).unwrap()[0].tag.as_deref(),
            Some("migrated")
        );
    }

    fn owned(
        id: &str,
        parent: Option<&str>,
        thread: ThreadKind,
        agent_id: Option<usize>,
    ) -> LogEntry {
        LogEntry {
            thread,
            agent_id,
            ..plain(id, parent)
        }
    }

    fn threads(store: &SqliteStore, session: &str) -> Vec<Row> {
        let rows = store.threads(session).unwrap();
        rows.into_iter()
            .map(|row| {
                (
                    row.id,
                    row.owner,
                    row.parent,
                    row.last_seq,
                    row.last_entry_id,
                )
            })
            .collect()
    }

    type Row = (ThreadId, AgentId, Option<(ThreadId, u64)>, u64, String);

    /// The thread each entry of the session is filed under, in
    /// append order.
    fn filed_under(store: &SqliteStore, session: &str) -> Vec<ThreadId> {
        let (_, records) = store.whole(session).unwrap();
        let filed = records.into_iter();
        filed.map(|(_, thread, _)| thread).collect()
    }

    /// A writer names the thread of each entry and creates the threads
    /// it needs. The store assigns the positions and answers them, and
    /// numbers the threads in the order they start. An import of the
    /// same entries, which has only their parent links to go by, files
    /// them the same.
    #[test]
    fn the_store_appends_where_its_writer_says_and_an_import_files_the_same() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path(), "p");
        let entries = [
            owned("root", None, ThreadKind::Meta, None),
            owned("u1", Some("root"), ThreadKind::Main, None),
            owned("s1", Some("u1"), ThreadKind::Sub, Some(1)),
            owned("u2", Some("u1"), ThreadKind::Main, None),
            owned("b1", Some("u1"), ThreadKind::Main, None),
            owned("context", Some("root"), ThreadKind::Meta, None),
            owned("r1", Some("root"), ThreadKind::Main, None),
        ];
        let none = SessionAnnotations::default();
        let seqs = |landed: Vec<Landed>| -> Vec<u64> {
            let seqs = landed.into_iter();
            seqs.map(|landed| landed.seq).collect()
        };
        // A session is created with its first thread.
        let mut write = store.begin_session("s", &none, time()).unwrap();
        let main = write.root().unwrap();
        let landed = write.append(main, &[&entries[0], &entries[1]]).unwrap();
        assert_eq!(seqs(landed), [1, 2]);
        write.commit().unwrap();
        // A sub-agent run and a branch both continue from `u1`. An entry
        // filed beside a thread does not move its end. A branch may
        // continue from the first entry.
        let mut write = store.begin("s", time()).unwrap();
        let sub = write.start_run(1, main, 2).unwrap();
        let mut landed = write.append(sub, &[&entries[2]]).unwrap();
        landed.extend(write.append(main, &[&entries[3]]).unwrap());
        let branch = write.fork(main, 2).unwrap();
        landed.extend(write.append(branch, &[&entries[4]]).unwrap());
        landed.extend(write.append(main, &[&entries[5]]).unwrap());
        let restart = write.fork(main, 1).unwrap();
        landed.extend(write.append(restart, &[&entries[6]]).unwrap());
        assert_eq!(
            store
                .threads("s")
                .unwrap()
                .iter()
                .map(|t| t.id)
                .collect::<Vec<_>>(),
            [main, sub, branch, restart]
        );
        // An appended entry leaves its thread's turn in the state it
        // implies, and these are input a model has to answer. A meta
        // entry says nothing of a turn.
        let working = Some(crate::TurnState::Working);
        let turns: Vec<_> = landed.iter().map(|landed| landed.turn).collect();
        assert_eq!(turns, [working, working, working, None, working]);
        assert_eq!(seqs(landed), [3, 4, 5, 6, 7]);
        assert_eq!(write.commit().unwrap().last_seq, 7);
        for thread in [main, sub, branch, restart] {
            assert_eq!(store.turn("s", thread).unwrap(), crate::TurnState::Working);
        }

        let expected = vec![
            (main, AgentId::Main, None, 4, "u2".to_owned()),
            (sub, AgentId::Sub(1), Some((main, 2)), 3, "s1".to_owned()),
            (branch, AgentId::Main, Some((main, 2)), 5, "b1".to_owned()),
            (restart, AgentId::Main, Some((main, 1)), 7, "r1".to_owned()),
        ];
        assert_eq!(threads(&store, "s"), expected);
        assert_eq!(
            filed_under(&store, "s"),
            [main, main, sub, main, branch, main, restart]
        );
        let written: Vec<_> = entries.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids(&store, "s"), written);

        // An import leaves every turn idle.
        let refs: Vec<&LogEntry> = entries.iter().collect();
        store
            .import_session("copy", &refs, time(), &none, None)
            .unwrap();
        let imported = filed_in_store(&store, "copy");
        for row in store.threads("copy").unwrap() {
            assert_eq!(store.turn("copy", row.id).unwrap(), crate::TurnState::Idle);
        }

        drop(store);
        let reopened =
            SqliteStore::open_project_read_only(&dir.path().join("sessions.sqlite3"), "p").unwrap();
        assert_eq!(filed_in_store(&reopened, "s"), imported);
        // The metadata beside the original thread now precedes the fork.
        let mut projected = expected;
        projected[2].3 = 6;
        assert_eq!(threads(&reopened, "s"), projected);
        assert_eq!(
            check_database(&dir.path().join("sessions.sqlite3")).unwrap(),
            [""; 0]
        );
    }

    /// A thread is created with the first input accepted for it and may
    /// hold no entry yet. Its first entry is appended like any other.
    #[test]
    fn a_thread_is_created_empty_with_its_input_and_appended_to_by_name() {
        let mut store = SqliteStore::in_memory("p").unwrap();
        let main = create(&mut store, &plain("root", None));
        let pending = PendingRow {
            id: "first".into(),
            kind: "follow_up".into(),
            body: "hello".into(),
        };
        let write = store.begin("s", time()).unwrap();
        let fork = write.fork(main, 1).unwrap();
        write.save_pending((AgentId::Main, fork), &pending).unwrap();
        write.commit().unwrap();
        let empty = (fork, AgentId::Main, Some((main, 1)), 1, "root".to_owned());
        assert_eq!(threads(&store, "s")[1], empty);
        assert_eq!(store.pending("s").unwrap(), [(fork, pending)]);

        // A sibling that starts at the same entry is another thread, and
        // the entry the input becomes goes to the one its writer names.
        let write = store.begin("s", time()).unwrap();
        let sibling = write.fork(main, 1).unwrap();
        write.commit().unwrap();
        let first = plain("first", Some("root"));
        assert_eq!(append(&store, fork, &[&first]).unwrap()[0].seq, 2);
        assert_eq!(filed_under(&store, "s"), [main, fork]);
        assert_eq!(store.pending("s").unwrap(), []);
        let ends: Vec<u64> = threads(&store, "s").iter().map(|row| row.3).collect();
        assert_eq!(ends, [1, 2, 1]);
        assert!(sibling > fork);
    }

    /// A small deterministic generator, so a failing case can be run again.
    struct Dice(u64);

    impl Dice {
        fn roll(&mut self, sides: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            usize::try_from(self.0 % u64::try_from(sides).unwrap()).unwrap()
        }
    }

    /// A session's entries in append order, each naming an earlier one as
    /// its parent: main entries that continue the last one or an earlier
    /// one, sub-agent runs that start on any entry and are continued,
    /// forked or taken over by another sub-agent, and meta entries.
    fn random_session(dice: &mut Dice, len: usize) -> Vec<LogEntry> {
        let mut entries = vec![owned("1", None, ThreadKind::Meta, None)];
        // The positions of the main entries and of each sub-agent's.
        let mut main: Vec<usize> = vec![1];
        let mut subs: Vec<Vec<usize>> = Vec::new();
        while entries.len() < len {
            let seq = entries.len() + 1;
            let any = |dice: &mut Dice, of: &[usize]| of[dice.roll(of.len())];
            let (thread, agent, parent) = match dice.roll(10) {
                // The main agent goes on from its last entry.
                0..=3 => (ThreadKind::Main, None, *main.last().unwrap()),
                // It starts over at an earlier one.
                4 => (ThreadKind::Main, None, any(dice, &main)),
                // A sub-agent is spawned, under a new number or a used one.
                5 => {
                    let n = dice.roll(subs.len() + 1);
                    (ThreadKind::Sub, Some(n), any(dice, &main))
                }
                // A sub-agent goes on from its last entry, or from an
                // earlier one, or from another sub-agent's.
                6..=8 if !subs.is_empty() => {
                    let n = dice.roll(subs.len());
                    let from = match dice.roll(6) {
                        0 => any(dice, &subs[n]),
                        1 => {
                            let other = dice.roll(subs.len());
                            any(dice, &subs[other])
                        }
                        _ => *subs[n].last().unwrap(),
                    };
                    (ThreadKind::Sub, Some(n), from)
                }
                // A meta entry, which may name any entry as its parent.
                _ => (ThreadKind::Meta, None, dice.roll(seq - 1) + 1),
            };
            match (thread, agent) {
                (ThreadKind::Main, _) => main.push(seq),
                (ThreadKind::Sub, Some(n)) if n == subs.len() => subs.push(vec![seq]),
                (ThreadKind::Sub, Some(n)) => subs[n].push(seq),
                _ => {}
            }
            let parent = parent.to_string();
            entries.push(owned(&seq.to_string(), Some(&parent), thread, agent));
        }
        entries
    }

    /// What the store holds of `session`: each thread in the order it
    /// started, as its owner, the position it continues from with that
    /// position's thread, and its last position. Then the thread of each
    /// entry. A thread is named by its place in that order.
    type Filing = (Vec<(AgentId, Option<(usize, u64)>, u64)>, Vec<usize>);

    fn filed_in_store(store: &SqliteStore, session: &str) -> Filing {
        let rows = threads(store, session);
        let place = |id: ThreadId| rows.iter().position(|row| row.0 == id).unwrap();
        let threads = rows.iter().map(|(_, owner, parent, last, _)| {
            let parent = parent.map(|(id, at)| (place(id), at));
            (*owner, parent, *last)
        });
        let of = filed_under(store, session).into_iter().map(place);
        (threads.collect(), of.collect())
    }

    /// Rows reach a session only through foreign keys, which SQLite
    /// enforces per connection.
    #[test]
    fn deleting_a_session_row_deletes_everything_filed_under_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path(), "p");
        let main = create(&mut store, &plain("root", None));
        let pending = PendingRow {
            id: "q".into(),
            kind: "follow_up".into(),
            body: "later".into(),
        };
        store
            .save_pending("s", (AgentId::Main, main), &pending)
            .unwrap();
        let task = TaskRow {
            id: 1,
            call_id: "call".into(),
            command: "sleep 1".into(),
            pid: 4242,
            process_start: 1,
            output_path: "out".into(),
            exit_path: "exit".into(),
            started_at: time(),
        };
        store
            .insert_task("s", (AgentId::Main, main), &task)
            .unwrap();
        // A sub-agent's run is a second thread.
        let run = owned("run", Some("root"), ThreadKind::Sub, Some(1));
        let mut write = store.begin("s", time()).unwrap();
        let thread = write.start_run(1, main, 1).unwrap();
        write.append(thread, &[&run]).unwrap();
        write.commit().unwrap();
        let rows = |store: &SqliteStore| -> Vec<i64> {
            ["threads", "entries", "pending", "tasks"]
                .iter()
                .map(|table| {
                    let sql = format!("SELECT COUNT(*) FROM {table}");
                    store.connection.query_row(&sql, [], |r| r.get(0)).unwrap()
                })
                .collect()
        };
        assert_eq!(rows(&store), [2, 2, 1, 1]);

        store
            .connection
            .execute("DELETE FROM sessions", [])
            .unwrap();
        assert_eq!(rows(&store), [0, 0, 0, 0]);
    }

    #[test]
    fn a_turn_is_set_on_a_thread_of_its_session_or_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path(), "p");
        let main = create(&mut store, &plain("root", None));
        let none = SessionAnnotations::default();
        let root = plain("root", None);
        store
            .import_session("other", &[&root], time(), &none, None)
            .unwrap();
        let other = filed_under(&store, "other")[0];

        for missing in [other, ThreadId::now_v7()] {
            let refused = store.set_turn("s", missing, crate::TurnState::Working);
            assert!(matches!(refused, Err(SqliteError::Invalid(_))));
        }
        assert_eq!(store.turn("s", main).unwrap(), crate::TurnState::Idle);
        assert_eq!(store.turn("other", other).unwrap(), crate::TurnState::Idle);

        store
            .set_turn("s", main, crate::TurnState::Working)
            .unwrap();
        assert_eq!(store.turn("s", main).unwrap(), crate::TurnState::Working);
    }

    /// One entry of `kind`.
    fn entry(
        id: &str,
        parent: Option<&str>,
        thread: ThreadKind,
        agent_id: Option<usize>,
        kind: LogEntryKind,
    ) -> LogEntry {
        LogEntry {
            entry: kind,
            ..owned(id, parent, thread, agent_id)
        }
    }

    fn said(input: u64, stop: aj_models::types::StopReason) -> LogEntryKind {
        use aj_models::types::{AssistantMessage, Message, Usage};
        let usage = Usage {
            input,
            total_tokens: input,
            ..Usage::default()
        };
        let message = Message::Assistant(AssistantMessage {
            usage,
            stop_reason: stop,
            ..AssistantMessage::empty()
        });
        LogEntryKind::Message {
            message: AgentMessage::wire(message),
        }
    }

    fn asked(text: &str) -> LogEntryKind {
        use aj_models::types::{Message, UserMessage};
        LogEntryKind::Message {
            message: AgentMessage::wire(Message::User(UserMessage::text(text))),
        }
    }

    /// Store session `s` with what a real one holds: a system prompt, two
    /// turns with a settings change, a response that was cut off, a
    /// sub-agent's run, a branch with a compaction, a label, pending work and
    /// a task for the main agent and for the sub-agent.
    fn a_session_with_everything(store: &mut SqliteStore) {
        use aj_models::types::StopReason;
        use {ThreadKind::Main, ThreadKind::Meta, ThreadKind::Sub};
        let settings = aj_agent::events::AgentSettings {
            context_window: 0,
            provider: "p".into(),
            model_id: "m".into(),
            thinking: "off".into(),
            thinking_display: String::new(),
            speed: "default".into(),
            verbosity: "default".into(),
        };
        let prompt = LogEntryKind::SystemPrompt {
            text: "be brief".into(),
        };
        let model = LogEntryKind::ModelChange {
            provider: "p".into(),
            model_id: "m2".into(),
            context_window: 0,
        };
        let spawn = LogEntryKind::SubAgentSpawn {
            inherit_context: false,
            task: "look".into(),
            tool_name: "agent".into(),
            call_id: None,
            background: false,
            settings,
        };
        let end = LogEntryKind::SubAgentEnd {
            conclusion: Default::default(),
            report: "found".into(),
        };
        let compaction = LogEntryKind::Compaction {
            summary: "so far".into(),
            first_kept_entry_id: "b1".into(),
            retained_user_entry_ids: vec!["u1".into()],
            tokens_before: 9,
            tokens_after: Some(4),
            details: None,
            usage: Default::default(),
        };
        let entries = [
            entry("root", None, Meta, None, prompt),
            entry("u1", Some("root"), Main, None, asked("one")),
            entry("a1", Some("u1"), Main, None, said(10, StopReason::ToolUse)),
            entry("model", Some("a1"), Main, None, model),
            entry("u2", Some("model"), Main, None, asked("two")),
            entry("a2", Some("u2"), Main, None, said(99, StopReason::Aborted)),
            entry("spawn", Some("a2"), Sub, Some(1), spawn),
            entry("s1", Some("spawn"), Sub, Some(1), asked("look")),
            entry("s2", Some("s1"), Sub, Some(1), said(5, StopReason::Stop)),
            entry("end", Some("s2"), Sub, Some(1), end),
            // A branch: `a1` is no longer its thread's last entry.
            entry("b1", Some("a1"), Main, None, asked("instead")),
            entry("b2", Some("b1"), Main, None, said(20, StopReason::Stop)),
            entry("kept", Some("b2"), Main, None, compaction),
        ];
        let refs: Vec<&LogEntry> = entries.iter().collect();
        let annotations = SessionAnnotations {
            tag: Some("label".into()),
            archived: true,
        };
        let imported = store.import_session("s", &refs, time(), &annotations, None);
        imported.unwrap();
        let filed = filed_under(store, "s");
        let (sub, fork) = (filed[6], filed[10]);
        assert_eq!(store.threads("s").unwrap().len(), 3);
        for (owner, id) in [((AgentId::Main, fork), 3), ((AgentId::Sub(0), sub), 5)] {
            let pending = PendingRow {
                id: format!("pending-{id}"),
                kind: "follow_up".into(),
                body: "later".into(),
            };
            store.save_pending("s", owner, &pending).unwrap();
            let task = TaskRow {
                id,
                call_id: format!("call-{id}"),
                command: "sleep 100".into(),
                pid: 4242,
                process_start: 1,
                output_path: "out".into(),
                exit_path: "exit".into(),
                started_at: time(),
            };
            store.insert_task("s", owner, &task).unwrap();
        }
    }

    /// What `sql` reads through, as SQLite plans it.
    fn plan(store: &SqliteStore, sql: &str) -> String {
        let explain = format!("EXPLAIN QUERY PLAN {sql}");
        let mut statement = store.connection.prepare(&explain).unwrap();
        let unbound = vec![rusqlite::types::Null; statement.parameter_count()];
        let steps = statement.query_map(rusqlite::params_from_iter(unbound), |row| {
            row.get::<_, String>(3)
        });
        let steps: Vec<String> = steps.unwrap().collect::<Result<_, _>>().unwrap();
        steps.join("; ")
    }

    /// Each read of a branch goes through the index made for it and none
    /// sorts: a sort would read every row before the first is returned.
    #[test]
    fn the_reads_of_a_branch_use_their_indexes_and_sort_nothing() {
        let store = SqliteStore::in_memory("p").unwrap();
        for (sql, index) in [
            (walk_sql(true), "COVERING INDEX entries_path"),
            (walk_sql(false), "COVERING INDEX entries_path"),
            (entries_sql(false), "INDEX entries_path"),
            (entries_sql(true), "INDEX entries_state"),
            (USAGE_SQL.to_owned(), "INDEX entries_usage"),
            (
                SUB_THREADS_WITH_WORK_SQL.to_owned(),
                "INDEX threads_session",
            ),
        ] {
            let plan = plan(&store, &sql);
            assert!(plan.contains(index), "{sql}: {plan}");
            assert!(!plan.contains("TEMP B-TREE"), "{sql}: {plan}");
        }
    }

    /// The state entries before a window are chosen by the list of types
    /// in the query. The index only makes that fast: without it, as for a
    /// build whose list has grown, the same entries are read.
    #[test]
    fn state_entries_are_read_the_same_without_their_index() {
        let mut store = SqliteStore::in_memory("p").unwrap();
        a_session_with_everything(&mut store);
        let read = |store: &SqliteStore| -> Vec<(ThreadId, Vec<String>)> {
            let threads = store.threads("s").unwrap();
            let state = threads.iter().map(|row| {
                let span = Span {
                    thread: row.id,
                    after: 0,
                    upto: u64::MAX,
                };
                let records = store.entries(span, true).unwrap();
                let ids = records.into_iter().map(|(_, entry)| entry.id);
                (row.id, ids.collect())
            });
            state.collect()
        };
        let indexed = read(&store);
        let ids: Vec<&[String]> = indexed.iter().map(|(_, ids)| ids.as_slice()).collect();
        assert_eq!(ids[0], ["root", "model"]);
        assert_eq!(ids[1], ["spawn", "end"]);
        assert_eq!(ids[2], ["kept"]);
        store
            .connection
            .execute_batch("DROP INDEX entries_state")
            .unwrap();
        let fallback = plan(&store, &entries_sql(true));
        assert!(
            fallback.contains("thread=? AND seq>? AND seq<?"),
            "{fallback}"
        );
        assert_eq!(read(&store), indexed);
    }

    /// The usage read off the index is what each entry says a completed
    /// response reported, and nothing for any other entry.
    #[test]
    fn the_usage_index_reports_what_the_entries_say() {
        let mut store = SqliteStore::in_memory("p").unwrap();
        a_session_with_everything(&mut store);
        let (threads, records) = store.whole("s").unwrap();
        let mut indexed = Vec::new();
        for row in &threads {
            let span = Span {
                thread: row.id,
                after: 0,
                upto: u64::MAX,
            };
            let reported = |seq, usage: aj_models::types::Usage| indexed.push((seq, usage.input));
            store.usage(span, false, reported).unwrap();
        }
        indexed.sort();
        // The usage a completed model response reported. An attempt that
        // failed or was cancelled persists the partial captured at that
        // moment and reports nothing.
        let said = records.iter().filter_map(|&(seq, _, ref entry)| {
            let message = match &entry.entry {
                LogEntryKind::Message { message } => message.as_stored_wire()?,
                _ => return None,
            };
            match message {
                aj_models::types::Message::Assistant(assistant)
                    if assistant.stop_reason.completed() =>
                {
                    Some((seq, assistant.usage.input))
                }
                _ => None,
            }
        });
        let said: Vec<(u64, u64)> = said.collect();
        // The response that was cut off reported 99 and is not counted.
        assert_eq!(said, [(3, 10), (9, 5), (12, 20)]);
        assert_eq!(indexed, said);
    }

    /// A walk visits the rows of its spans in append order or against it,
    /// whatever threads they are of and however their positions
    /// interleave, keeps one type when asked to, and stops when told.
    #[test]
    fn a_walk_merges_its_spans_in_order() {
        let none = SessionAnnotations::default();
        let mut dice = Dice(7);
        for round in 0..6 {
            let mut store = SqliteStore::in_memory("p").unwrap();
            let entries = random_session(&mut dice, 40 + round * 150);
            let refs: Vec<&LogEntry> = entries.iter().collect();
            store
                .import_session("s", &refs, time(), &none, None)
                .unwrap();
            let filed = filed_under(&store, "s");
            let threads = store.threads("s").unwrap();
            let last = u64::try_from(filed.len()).unwrap();
            // Some threads whole, some in part, some left out.
            let mut spans = Vec::new();
            for row in &threads {
                let (after, upto) = match dice.roll(4) {
                    0 => continue,
                    1 => (0, u64::MAX),
                    _ => {
                        let after = u64::try_from(dice.roll(filed.len())).unwrap();
                        (
                            after,
                            after + u64::try_from(dice.roll(filed.len())).unwrap(),
                        )
                    }
                };
                spans.push(Span {
                    thread: row.id,
                    after,
                    upto,
                });
            }
            let mut expected: Vec<(u64, ThreadId)> = (1..=last)
                .zip(filed.iter().copied())
                .filter(|(seq, thread)| {
                    let mut spans = spans.iter();
                    spans.any(|span| {
                        span.thread == *thread && span.after < *seq && *seq <= span.upto
                    })
                })
                .collect();
            for descending in [false, true] {
                if descending {
                    expected.reverse();
                }
                let walked = |kind: Option<&str>, stop: usize| {
                    let mut seen = Vec::new();
                    let visit = |row: Shape<'_>| {
                        assert_eq!(row.kind, "internal_context");
                        seen.push((row.seq, row.thread));
                        seen.len() < stop
                    };
                    store.walk(&spans, descending, kind, visit).unwrap();
                    seen
                };
                assert_eq!(walked(None, usize::MAX), expected, "round {round}");
                let some = Some("internal_context");
                assert_eq!(walked(some, usize::MAX), expected, "round {round}");
                assert_eq!(walked(Some("user"), usize::MAX), [], "round {round}");
                let few = expected.len().min(20);
                assert_eq!(walked(None, few.max(1)), expected[..few], "round {round}");
            }
        }
    }

    /// What the full-text index holds, as its readers query it: the
    /// session and position of each entry matching `query`.
    fn matches(store: &SqliteStore, query: &str) -> Vec<(String, i64)> {
        let sql = "SELECT s.name, t.seq FROM entry_text t JOIN threads th ON th.id = t.thread JOIN sessions s ON s.id = th.session
                   WHERE entry_text MATCH ?1 ORDER BY s.name, t.seq";
        let mut statement = store.connection.prepare(sql).unwrap();
        let rows = statement.query_map([query], |row| Ok((row.get(0)?, row.get(1)?)));
        rows.unwrap().collect::<Result<_, _>>().unwrap()
    }

    /// The prose of user and assistant messages is searchable from the
    /// commit that stores it, whether appended or imported, and nothing
    /// else is. A database that held entries before the index existed is
    /// indexed the same by the migration.
    #[test]
    fn user_and_assistant_text_is_indexed_as_it_is_stored() {
        use aj_models::types::{
            AssistantContent, AssistantMessage, Message, ThinkingContent, ToolResultMessage,
            UserContent, UserMessage,
        };
        use {ThreadKind::Main, ThreadKind::Sub};
        let wire = |message| LogEntryKind::Message {
            message: AgentMessage::wire(message),
        };
        let thinking = AssistantContent::Thinking(ThinkingContent {
            thinking: "pondering walrus".into(),
            thinking_signature: None,
            redacted: false,
        });
        let answer = wire(Message::Assistant(AssistantMessage {
            content: vec![
                AssistantContent::text("the walrus migrates"),
                thinking.clone(),
                AssistantContent::text("in winter"),
            ],
            ..AssistantMessage::empty()
        }));
        let silent = wire(Message::Assistant(AssistantMessage {
            content: vec![thinking],
            ..AssistantMessage::empty()
        }));
        let picture = wire(Message::User(UserMessage::new(vec![
            UserContent::image("walrus", "image/png"),
            UserContent::text("what is this?"),
        ])));
        let result = wire(Message::ToolResult(ToolResultMessage::text(
            "call", "bash", "walrus", false,
        )));

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.sqlite3");
        let mut store = SqliteStore::open_project(&path, "p").unwrap();
        let main = create(&mut store, &plain("root", None));
        let entries = [
            entry(
                "u1",
                Some("root"),
                Main,
                None,
                asked("where does the walrus go"),
            ),
            entry("a1", Some("u1"), Main, None, answer),
            entry("r1", Some("a1"), Main, None, result),
            entry("a2", Some("r1"), Main, None, silent),
            entry("u2", Some("a2"), Main, None, picture),
        ];
        let refs: Vec<&LogEntry> = entries.iter().collect();
        append(&store, main, &refs).unwrap();
        let child = [
            plain("root", None),
            entry("s1", Some("root"), Sub, Some(1), asked("count the walrus")),
        ];
        let refs: Vec<&LogEntry> = child.iter().collect();
        let none = SessionAnnotations::default();
        store
            .import_session("other", &refs, time(), &none, None)
            .unwrap();

        let s = |seq| ("s".to_owned(), seq);
        // Not the thinking, the tool result or the image, and no row for
        // the entry without text.
        let walrus = vec![("other".to_owned(), 2), s(2), s(3)];
        assert_eq!(matches(&store, "walrus"), walrus);
        assert_eq!(matches(&store, "pondering"), []);
        // An entry's text blocks are one row, in their order. Words are
        // stemmed.
        assert_eq!(matches(&store, "migrating"), [s(3)]);
        assert_eq!(matches(&store, "\"migrates in winter\""), [s(3)]);
        assert_eq!(matches(&store, "this"), [s(6)]);
        let indexed = |store: &SqliteStore| -> i64 {
            let sql = "SELECT COUNT(*) FROM entry_text";
            store
                .connection
                .query_row(sql, [], |row| row.get(0))
                .unwrap()
        };
        assert_eq!(indexed(&store), 4);

        // A genuine pre-index database with the same entries. Do not
        // simulate a downgrade by undoing every subsequent migration.
        let old_path = dir.path().join("pre-index.sqlite3");
        let before = &MIGRATIONS[..2];
        let connection = Connection::open(&old_path).unwrap();
        for (_, sql) in before {
            connection.execute_batch(sql).unwrap();
        }
        connection
            .execute("ATTACH ?1 AS current", [path.to_str().unwrap()])
            .unwrap();
        connection.execute_batch(
            "INSERT INTO sessions(id, project, name, archived, last_seq, updated_at)
                SELECT id, project, name, archived, last_seq, updated_at FROM current.session_activity;
             INSERT INTO threads(id,session,kind,agent,parent,forked_at,last_seq,turn)
                SELECT t.rowid,t.session,t.kind,t.agent,p.rowid,t.forked_at,t.last_seq,t.turn FROM current.threads t LEFT JOIN current.threads p ON p.id=t.parent;
             INSERT INTO entries SELECT t.session,e.seq,t.rowid,e.entry_id,e.type,e.entry FROM current.entries e JOIN current.threads t ON t.id=e.thread;
             DETACH current;"
        ).unwrap();
        connection.pragma_update(None, "user_version", 2).unwrap();
        connection
            .pragma_update(None, "application_id", fingerprint(before))
            .unwrap();
        drop(connection);
        let store = SqliteStore::open_project(&old_path, "p").unwrap();
        let migrated_name = |entry: &str| -> String {
            store.connection.query_row(
                "SELECT s.name FROM sessions s JOIN threads t ON t.session=s.id JOIN entries e ON e.thread=t.id WHERE e.entry_id=?1",
                [entry], |r|r.get(0)
            ).unwrap()
        };
        let main = migrated_name("u1");
        let other = migrated_name("s1");
        let mut expected = vec![(other.clone(), 2), (main.clone(), 2), (main.clone(), 3)];
        expected.sort();
        assert_eq!(matches(&store, "walrus"), expected);
        assert_eq!(
            matches(&store, "\"migrates in winter\""),
            [(main.clone(), 3)]
        );
        assert_eq!(indexed(&store), 4);
        store
            .connection
            .execute("DELETE FROM sessions WHERE name = ?1", [main])
            .unwrap();
        assert_eq!(matches(&store, "walrus"), [(other, 2)]);
        assert_eq!(indexed(&store), 1);
    }

    #[test]
    fn thread_tag_migration_preserves_visible_names() {
        for (old, root, expected) in [
            (Some("session"), None, Some("session")),
            (Some("visible"), Some("hidden"), Some("visible")),
            (None, Some("thread"), Some("thread")),
            (Some("same"), Some("same"), Some("same")),
            (None, None, None),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("sessions.sqlite3");
            let mut connection = Connection::open(&path).unwrap();
            for (_, sql) in &MIGRATIONS[..4] {
                connection.execute_batch(sql).unwrap();
            }
            connection.pragma_update(None, "user_version", 4).unwrap();
            connection
                .pragma_update(None, "application_id", fingerprint(&MIGRATIONS[..4]))
                .unwrap();
            connection.execute(
                "INSERT INTO sessions (project, name, label, archived, updated_at) VALUES ('p', 's', ?1, 1, '2026-01-01T00:00:00Z')",
                [old],
            ).unwrap();
            connection.execute(
                "INSERT INTO threads (session, kind, last_seq, label) VALUES (1, 'main', 0, ?1)",
                [root],
            ).unwrap();
            migrate(&mut connection).unwrap();
            drop(connection);
            let store = SqliteStore::open_project(&path, "p").unwrap();
            let name = store.list_sessions().unwrap().remove(0).0.id;
            assert_eq!(store.annotations(&name).unwrap().tag.as_deref(), expected);
            assert!(store.annotations(&name).unwrap().archived);
            assert_eq!(store.branches(&name).unwrap()[0].tag.as_deref(), expected);
            let columns: i64 = store
                .connection
                .query_row(
                    "SELECT COUNT(*) FROM pragma_table_info('sessions') WHERE name = 'label'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(columns, 0, "no duplicate tag fact");
        }
    }

    #[test]
    fn deleting_continuations_reclaims_shared_history_only_after_the_last_reference() {
        use aj_models::types::{Message, UserMessage};
        let dir = tempfile::tempdir().unwrap();
        let mut store = open(dir.path(), "p");
        let message = |id: &str, parent| LogEntry {
            entry: LogEntryKind::Message {
                message: AgentMessage::wire(Message::User(UserMessage::text(id))),
            },
            ..plain(id, parent)
        };
        let main = create(&mut store, &message("root", None));
        let mut write = store.begin("s", time()).unwrap();
        let alt = write.fork(main, 1).unwrap();
        write
            .append(
                alt,
                &[
                    &message("shared", Some("root")),
                    &message("exclusive", Some("shared")),
                ],
            )
            .unwrap();
        let experiment = write.fork(alt, 2).unwrap();
        write
            .append(experiment, &[&message("leaf", Some("shared"))])
            .unwrap();
        let child = write.start_run(1, alt, 2).unwrap();
        write
            .append(
                child,
                &[&owned("child", Some("shared"), ThreadKind::Sub, Some(1))],
            )
            .unwrap();
        write.commit().unwrap();
        for (thread, owner) in [
            (alt, AgentId::Main),
            (child, AgentId::Sub(1)),
            (main, AgentId::Main),
        ] {
            store
                .save_pending(
                    "s",
                    (owner, thread),
                    &PendingRow {
                        id: thread.to_string(),
                        kind: "follow_up".into(),
                        body: "later".into(),
                    },
                )
                .unwrap();
        }
        let preview = store.delete("s", Some(alt), None).unwrap();
        assert_eq!((preview.entries, preview.agents), (1, 0));
        assert_eq!(matches(&store, "exclusive").len(), 1);
        store
            .connection
            .execute_batch(
                "CREATE TRIGGER refuse BEFORE UPDATE OF history_only ON threads
            BEGIN SELECT RAISE(ABORT, 'refused'); END;",
            )
            .unwrap();
        assert!(store.delete("s", Some(alt), Some(&preview)).is_err());
        assert_eq!(
            ids(&store, "s"),
            ["root", "shared", "exclusive", "leaf", "child"]
        );
        store
            .connection
            .execute_batch("DROP TRIGGER refuse")
            .unwrap();
        store.delete("s", Some(alt), Some(&preview)).unwrap();
        assert_eq!(ids(&store, "s"), ["root", "shared", "child", "leaf"]);
        assert!(matches(&store, "exclusive").is_empty());
        assert_eq!(matches(&store, "shared").len(), 1);
        let pending = store.pending("s").unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].0, main);

        let preview = store.delete("s", Some(experiment), None).unwrap();
        assert_eq!((preview.entries, preview.agents), (3, 1));
        store.delete("s", Some(experiment), Some(&preview)).unwrap();
        assert_eq!(ids(&store, "s"), ["root"]);
        assert!(matches(&store, "shared").is_empty());
        assert_eq!(store.threads("s").unwrap().len(), 1);
        let write = store.begin("s", time()).unwrap();
        let next = write.fork(main, 1).unwrap();
        assert_eq!(
            write.metadata.last_seq, 1,
            "only the surviving Main clock counts"
        );
        assert!(next > child);
        write.commit().unwrap();
        for id in [next, main] {
            let plan = store.delete("s", Some(id), None).unwrap();
            assert_eq!(plan.session_deleted, id == main);
            store.delete("s", Some(id), Some(&plan)).unwrap();
        }
        assert!(!store.contains_session("s").unwrap());
        assert!(matches(&store, "root").is_empty());
        let mut sibling = open(dir.path(), "other");
        create(&mut sibling, &plain("unrelated", None));
        assert_ne!(sibling.session("s").unwrap(), Some(1));
        assert!(store.threads("s").unwrap().is_empty());
    }

    /// The fingerprint a database carries after each released migration.
    /// A released migration that is edited, in a byte, fails here and not
    /// when a user opens a database. A new migration adds a line. No line
    /// is ever changed.
    #[test]
    fn released_migrations_keep_their_fingerprints() {
        const RELEASED: &[(&str, i64)] = &[
            ("001-initial", 300_317_207),
            ("002-run-end-index", 1983080975),
            ("003-entry-text", 1061672697),
            ("004-branch-annotations", 1321727795),
            ("005-thread-tags", 739180031),
            ("006-deletion", 1824222615),
            ("007-thread-pending", 1644994739),
            ("008-thread-tasks", 670282733),
            ("009-thread-entries", 771396793),
            ("010-local-sequences", 958889023),
            ("011-legacy-imports", 165168719),
            ("012-thread-uuid", 1941798511),
            ("013-session-uuid", 648966443),
        ];
        let pinned: Vec<(&str, i64)> = (1..=MIGRATIONS.len())
            .map(|applied| {
                (
                    MIGRATIONS[applied - 1].0,
                    fingerprint(&MIGRATIONS[..applied]),
                )
            })
            .collect();
        assert_eq!(pinned, RELEASED);
    }

    #[test]
    fn a_database_this_build_cannot_read_is_refused_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.sqlite3");
        drop(open(dir.path(), "p"));
        assert_eq!(check_database(&path).unwrap(), Vec::<String>::new());
        // A newer build has applied migrations this one does not know.
        let connection = Connection::open(&path).unwrap();
        connection.pragma_update(None, "user_version", 999).unwrap();
        drop(connection);
        assert!(matches!(
            SqliteStore::open_project(&path, "p"),
            Err(SqliteError::Version(999))
        ));
        assert!(matches!(
            SqliteStore::open_project_read_only(&path, "p"),
            Err(SqliteError::Version(999))
        ));
        let problems = check_database(&path).unwrap();
        assert!(
            problems.len() == 1 && problems[0].contains("999"),
            "{problems:?}"
        );

        // The right count of migrations whose text was not this build's:
        // another lineage's build applied them.
        let edited = dir.path().join("edited.sqlite3");
        drop(SqliteStore::open_project(&edited, "p").unwrap());
        let connection = Connection::open(&edited).unwrap();
        connection.pragma_update(None, "application_id", 7).unwrap();
        drop(connection);
        assert!(matches!(
            SqliteStore::open_project(&edited, "p"),
            Err(SqliteError::Format)
        ));
        assert!(matches!(
            SqliteStore::open_project_read_only(&edited, "p"),
            Err(SqliteError::Format)
        ));
        assert_eq!(check_database(&edited).unwrap().len(), 1);

        // Tables without a migration count are not this build's either.
        let foreign = dir.path().join("foreign.sqlite3");
        let connection = Connection::open(&foreign).unwrap();
        connection
            .execute_batch("CREATE TABLE sessions (id TEXT)")
            .unwrap();
        drop(connection);
        assert!(matches!(
            SqliteStore::open_project(&foreign, "p"),
            Err(SqliteError::Version(0))
        ));
        let tables: i64 = Connection::open(&foreign)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM sqlite_master", [], |row| row.get(0))
            .unwrap();
        assert_eq!(tables, 1, "nothing was added to it");
    }
}

mod deletion;
pub use deletion::Deletion;
