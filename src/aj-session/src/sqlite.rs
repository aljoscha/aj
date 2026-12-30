//! Project-scoped, append-only session entries in a shared database.
//!
//! Each entry belongs to a thread. A user thread and its sub-agents
//! share one sequence. The timeline projects the sequences for readers.
//!
//! A thread is read by thread: [`SqliteStore::entries`] reads a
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
//! One host writes a user thread at a time, which its lock enforces. The
//! store does not acquire that lock, repair history, or decide when a session
//! becomes durable. Callers own those policies.
//!
//! A write that finds the database locked by another connection for longer
//! than the busy timeout fails with an error [`SqliteError::is_busy`]
//! recognizes. It has changed nothing and can be tried again.

mod binary;
mod export;
mod timeline;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;
pub(crate) use timeline::Timeline;
use uuid::Uuid;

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

/// Selects the state entries: `type IN (...)` over
/// [`threads::STATE_TYPES`]. The list decides which rows a query returns.
/// The `entries_state` index only makes that fast, and only while its
/// frozen list is this one: a query with another list reads the same
/// rows through `entries_path`.
static STATE: LazyLock<String> =
    LazyLock::new(|| format!("type IN {}", sql_list(&[threads::STATE_TYPES])));

// A cursor identifies a sequence within one Main and its sub-agents.
// Recurse for legacy nested runs, never into another Main.
const OWNED: &str = "WITH RECURSIVE owned(id) AS (
    SELECT ?1 UNION ALL SELECT t.id FROM owned o JOIN threads t INDEXED BY threads_runs ON t.parent=o.id WHERE t.kind='sub'
)";

fn point_query(column: &str) -> String {
    format!("{OWNED} SELECT {column} FROM entries WHERE thread IN owned AND seq=?2")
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

// Ancestors end at their fork points. A child can be active beyond
// that point, so find its historical tip with a bounded index seek.
static HISTORY_TIPS: LazyLock<String> = LazyLock::new(|| {
    format!(
    "{}, tips AS MATERIALIZED (
        SELECT t.id, t.kind, t.agent, t.parent, t.forked_at, t.ordinal, t.history_only,
               t.label, t.archived, CASE WHEN t.last_seq <= h.upto THEN t.last_seq ELSE
               (SELECT seq FROM entries WHERE thread=t.id AND seq<=h.upto ORDER BY seq DESC LIMIT 1)
               END AS tip
        FROM history h CROSS JOIN threads t ON t.id=h.id
    )
    SELECT th.id, th.kind, th.agent, th.parent, th.forked_at, th.tip, e.entry_id, th.history_only, th.label, th.archived
    FROM tips th LEFT JOIN entries e ON e.thread=CASE WHEN th.tip=0 THEN th.parent ELSE th.id END
        AND e.seq=CASE WHEN th.tip=0 THEN th.forked_at ELSE th.tip END
    ORDER BY th.ordinal", timeline::HISTORY
)
});

static HISTORY_ENTRIES: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{} SELECT e.thread, e.entry, e.seq FROM history h
        CROSS JOIN entries e ON e.thread=h.id AND e.seq<=h.upto",
        timeline::HISTORY
    )
});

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
    ("014-binary-identities", include_str!("sqlite/014.sql")),
    ("015-thread-directory", include_str!("sqlite/015.sql")),
    (
        "016-sub-agent-edges",
        "CREATE INDEX threads_runs ON threads(parent) WHERE kind='sub';",
    ),
    (
        "017-user-prompts",
        "CREATE INDEX entries_prompts ON entries(thread, seq) WHERE type='user';",
    ),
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

/// Session, thread and entry identities are UUIDs. The ordinal, not
/// the UUID, records thread creation order. Fork anchors name the
/// entry a thread continues from (a thread) or was spawned at (a sub-agent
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
///   how a thread is read: its thread, then the one it continues from up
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
/// the UUID of the entry it becomes.
///
/// `tasks` holds the task records of the running commands that outlive
/// the process (see [`TaskRow`]). A row is deleted when its task ends, in
/// the transaction that saves the task notification. The user thread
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
    session: Uuid,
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

/// Session-scoped display state, independent of thread selection and history.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SessionAnnotations {
    /// Original root thread tag, projected for session-level callers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    pub archived: bool,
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
    /// Last cursor in a selected history or sum of all user clocks for a
    /// session-wide read. Not a stored entry address.
    pub last_seq: u64,
    /// Most recent thread activity, falling back to session creation time.
    pub updated_at: DateTime<Utc>,
}

/// One SQLite connection bound to an immutable project scope.
///
/// Mutations are atomic and never replace existing entries. The caller
/// holds one user thread's lock across its read and append lifecycle.
/// Siblings may have separate writers. SQLite serializes transactions
/// across the store, and a statement waits for
/// another connection's lock up to the busy timeout, five seconds unless
/// [`Self::set_busy_timeout`] says otherwise.
pub struct SqliteStore {
    pub(crate) timeline: Timeline,
    connection: Connection,
    project_id: String,
    read_only: bool,
    pub(crate) destination: Option<PathBuf>,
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
            destination: None,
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
            destination: None,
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
            destination: None,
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
        // The writer's cursors belong to its own epoch. A sibling may have
        // committed through another connection. Read topology and entries
        // against one fresh projection without changing a live writer.
        let timeline = Timeline::default();
        let rows = self.thread_rows(session, &timeline)?;
        let mut ordered = self.project_entries(session, &timeline)?;
        export::order_for_export(&rows, &mut ordered)?;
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
                version: 4,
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
        if applied < 14 {
            return Ok(tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM sessions WHERE project=?1 AND name=?2)",
                params![project, source],
                |row| row.get(0),
            )?);
        }
        Ok(session_row(&tx, project, source)?.is_some())
    }

    pub(crate) fn has_session_uuid(&self, id: Uuid) -> Result<bool, SqliteError> {
        Ok(self.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?1)",
            [id],
            |row| row.get(0),
        )?)
    }

    pub(crate) fn has_entry_uuid(&self, id: Uuid) -> Result<bool, SqliteError> {
        Ok(self.connection.query_row("SELECT EXISTS(SELECT 1 FROM entries WHERE entry_id=?1 UNION ALL SELECT 1 FROM pending WHERE id=?1)",[id],|row| row.get(0))?)
    }

    pub(crate) fn thread_directory(
        &self,
        session: &str,
        thread: ThreadId,
    ) -> Result<Option<PathBuf>, SqliteError> {
        let path: Option<Vec<u8>> = self.connection.query_row(
            "SELECT working_directory FROM threads WHERE id=?1 AND kind='main'
             AND session=?2 AND session IN (SELECT id FROM sessions WHERE project=?3)",
            params![thread, key(session)?, self.project_id],
            |r| r.get(0),
        )?;
        Ok(path.map(|bytes| PathBuf::from(std::ffi::OsString::from_vec(bytes))))
    }

    /// Record a legacy directory under the caller's session writer lock.
    pub(crate) fn adopt_directory(
        &self,
        session: &str,
        thread: ThreadId,
        path: &Path,
    ) -> Result<(), SqliteError> {
        let (tx, id) = self.write(session)?;
        let changed=tx.execute("UPDATE threads SET working_directory=?1 WHERE id=?2 AND session=?3 AND kind='main' AND working_directory IS NULL",params![path.as_os_str().as_bytes(),thread,id])?;
        if changed != 1 {
            return Err(SqliteError::Invalid(
                "thread directory changed during resume".into(),
            ));
        }
        tx.commit()?;
        Ok(())
    }

    fn import_directory(&self) -> Result<PathBuf, SqliteError> {
        let path = match &self.destination {
            Some(path) => path.clone(),
            None => std::env::current_dir()?,
        };
        check_directory(&path)?;
        Ok(path)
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
        if tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?1)",
            [key(id)?],
            |row| row.get::<_, bool>(0),
        )? {
            return Err(SqliteError::SessionExists(id.into()));
        }
        if let Some(source) = legacy_source {
            tx.execute(
                "INSERT INTO legacy_imports(project,original_id) VALUES (?1,?2)",
                params![self.project_id, source],
            )?;
        }
        tx.execute(
            "INSERT INTO sessions (project, id, archived, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![self.project_id, key(id)?, archived, timestamp(updated_at)],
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
        let directory = legacy_source
            .is_none()
            .then(|| self.import_directory())
            .transpose()?;
        let tx = self.begin_import(
            id,
            data.header.annotations.archived,
            updated_at,
            legacy_source,
        )?;
        let session = key(id)?;
        let mut remap = std::collections::HashMap::new();
        // Legacy local IDs have no creation time. Use the first dated
        // entry each thread owns, not the time we happened to import it.
        let mut created = std::collections::HashMap::new();
        if data.header.version < 3 {
            for owned in &data.entries {
                if let Some(at) = owned.entry.timestamp {
                    created.entry(owned.thread).or_insert(at);
                }
            }
        }
        // Allocate threads in header order, including empty ones. Their
        // parent links are needed for agent clocks. Replace file offsets
        // with the parent entries' own sequences before committing.
        for thread in &data.header.threads {
            let parent = thread.parent.map(|(parent, _)| remap[&parent]);
            let at = thread.parent.map(|(_, at)| integer(at)).transpose()?;
            let new_id = match thread.id {
                crate::jsonl::ExportId::Local(_) => migration_uuid(created.remove(&thread.id)),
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
                tx.prepare_cached("SELECT EXISTS(SELECT 1 FROM entries WHERE entry_id=?1 UNION ALL SELECT 1 FROM pending WHERE id=?1)")?;
            let mut statement = tx.prepare_cached(INSERT_ENTRY)?;
            for (position, owned) in (1_u64..).zip(&data.entries) {
                let entry = &owned.entry;
                if data.header.version >= 3
                    && existing.query_row([key(&entry.id)?], |r| r.get::<_, bool>(0))?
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
                    params![seq, thread, key(&entry.id)?, row_type(entry)?, text],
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
                    anchor.execute(params![
                        remap[&thread.id],
                        key(&data.entries[index].entry.id)?
                    ])?;
                }
            }
        }

        if let Some(path) = directory {
            tx.execute(
                "UPDATE threads SET working_directory=?1 WHERE session=?2 AND kind='main'",
                params![path.as_os_str().as_bytes(), session],
            )?;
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
        let directory = legacy_source
            .is_none()
            .then(|| self.import_directory())
            .transpose()?;
        let tx = self.begin_import(session_id, annotations.archived, updated_at, legacy_source)?;
        let session = key(session_id)?;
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
        if let Some(path) = directory {
            tx.execute(
                "UPDATE threads SET working_directory=?1 WHERE session=?2 AND kind='main'",
                params![path.as_os_str().as_bytes(), session],
            )?;
        }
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
            last_seq: self.timeline.end(),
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
            "INSERT INTO sessions (project, id, archived, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![
                self.project_id,
                key(session_id)?,
                annotations.archived,
                timestamp(updated_at)
            ],
        )?;
        let session = key(session_id)?;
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

    /// Prime a single user thread's cursor mapping within the caller's
    /// SQLite snapshot, before reading its metadata, threads and pending work.
    pub(crate) fn select_history(
        &self,
        session_id: &str,
        thread: ThreadId,
    ) -> Result<(), SqliteError> {
        let Some(session) = self.session(session_id)? else {
            return Ok(());
        };
        self.timeline.select(&self.connection, session, thread)
    }

    /// Return metadata without decoding any entries. Missing sessions yield None.
    pub fn session_metadata(
        &self,
        session_id: &str,
    ) -> Result<Option<SessionMetadata>, SqliteError> {
        validate_session_id(session_id)?;
        if let Some(session) = canonical_uuid(session_id)
            && let Some(thread) = self.timeline.selected(session)
        {
            let metadata = self.connection.query_row(
                "SELECT s.id, ?3, COALESCE(t.updated_at, s.created_at)
                 FROM sessions s JOIN threads t ON t.session=s.id
                 WHERE s.id=?1 AND t.id=?2 AND t.kind='main' AND NOT t.history_only AND s.project=?4",
                params![session, thread, bound(self.timeline.end()), self.project_id],
                metadata_row,
            ).optional()?;
            return Ok(metadata.map(|(_, metadata)| metadata));
        }
        Ok(stored_session(&self.connection, &self.project_id, session_id)?.map(|(_, m)| m))
    }

    /// Every session of this project as a listing shows it, sorted by
    /// session identity. One statement, so each row and the rows together
    /// are one snapshot. No entries are decoded.
    pub fn list_sessions(&self) -> Result<Vec<(SessionMetadata, SessionAnnotations)>, SqliteError> {
        let mut stmt = self.connection.prepare_cached(
            "SELECT id, last_seq, updated_at,
                    (SELECT label FROM threads WHERE session = s.id AND kind = 'main' AND NOT history_only ORDER BY ordinal LIMIT 1),
                    archived FROM session_activity s WHERE project = ?1 ORDER BY id",
        )?;
        let rows = stmt.query_map([&self.project_id], |row| {
            let annotations = SessionAnnotations {
                tag: row.get(3)?,
                archived: row.get(4)?,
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

    pub(crate) fn user_thread_session(
        &self,
        thread: ThreadId,
    ) -> Result<Option<Uuid>, SqliteError> {
        Ok(self
            .connection
            .query_row(
                "SELECT session FROM threads WHERE id=?1 AND kind='main' AND NOT history_only",
                [thread],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub(crate) fn session_project(&self, session: Uuid) -> Result<Option<String>, SqliteError> {
        Ok(self
            .connection
            .query_row(
                "SELECT project FROM sessions WHERE id=?1",
                [session],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub(crate) fn host_listing(&self) -> Result<Vec<crate::HostListingRow>, SqliteError> {
        let mut directory = std::collections::HashMap::<String, Vec<crate::ThreadSummary>>::new();
        for (session, thread) in self.directory(None, None)? {
            directory.entry(session).or_default().push(thread);
        }
        let mut statement = self.connection.prepare_cached(
            "SELECT id,last_seq,updated_at,project,archived FROM session_activity",
        )?;
        let mut rows = statement.query([])?;
        let mut sessions = Vec::new();
        while let Some(row) = rows.next()? {
            let (_, m) = metadata_row(row)?;
            let threads = directory.remove(&m.id).unwrap_or_default();
            let listing = crate::SessionListing {
                tag: threads.first().and_then(|thread| thread.tag.clone()),
                metadata: crate::SessionMetadata::new(m.id, m.updated_at, m.last_seq),
                archived: row.get(4)?,
            };
            sessions.push((row.get(3)?, listing, threads));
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
                        archived FROM sessions WHERE project = ?1 AND id = ?2",
                params![self.project_id, canonical_uuid(session_id)],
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
            &format!("UPDATE sessions SET {column} = ?3 WHERE project = ?1 AND id = ?2"),
            params![self.project_id, canonical_uuid(session_id), value],
        )?;
        if changed == 0 {
            return Err(SqliteError::SessionNotFound(session_id.to_owned()));
        }
        Ok(())
    }

    /// One writer's directory facts. Use its clock and owned runs rather
    /// than aggregating every session sibling on an explicit open.
    pub(crate) fn writer_info(
        &self,
        session: &str,
        id: ThreadId,
    ) -> Result<crate::branches::WriterInfo, SqliteError> {
        self.connection.query_row(
            "SELECT t.label,t.archived,t.clock,COALESCE(t.updated_at,s.created_at),
              COALESCE((SELECT CASE WHEN json_valid(e.entry) THEN json_extract(e.entry, '$.timestamp') END
                  FROM entries e WHERE e.seq=t.clock
                  AND e.thread=CASE WHEN t.last_seq=t.clock THEN t.id
                      ELSE (SELECT id FROM threads INDEXED BY threads_runs WHERE parent=t.id AND kind='sub' AND last_seq=t.clock) END),
                  (SELECT CASE WHEN json_valid(e.entry) THEN json_extract(e.entry, '$.timestamp') END
                    FROM entries e WHERE e.thread=t.id AND e.seq=1),
                  CASE WHEN t.parent IS NOT NULL THEN NULL WHEN t.clock=0 THEN s.created_at ELSE '1970-01-01T00:00:00Z' END)
              FROM threads t JOIN sessions s ON t.session=s.id
              WHERE t.session=?1 AND s.project=?2 AND t.id=?3 AND t.kind='main' AND NOT t.history_only",
            params![key(session)?,self.project_id,id],|row|Ok(crate::branches::WriterInfo{
                tag:row.get(0)?,archived:row.get(1)?,clock:unsigned_column(row,2)?,updated_at:time_column(row,3)?,last_activity:activity_column(row,4,id)?,
            })).map_err(Into::into)
    }

    pub(crate) fn first_user_thread(&self, session: &str) -> Result<Option<ThreadId>, SqliteError> {
        Ok(self.connection.query_row("SELECT t.id FROM threads t JOIN sessions s ON s.id=t.session
            WHERE t.session=?1 AND s.project=?2 AND t.kind='main' AND NOT t.history_only ORDER BY t.ordinal LIMIT 1",
            params![key(session)?,self.project_id],|row|row.get(0)).optional()?)
    }

    pub(crate) fn has_user_thread(
        &self,
        session: &str,
        thread: ThreadId,
    ) -> Result<bool, SqliteError> {
        Ok(self.connection.query_row("SELECT EXISTS(SELECT 1 FROM threads t JOIN sessions s ON s.id=t.session
            WHERE t.id=?1 AND t.session=?2 AND s.project=?3 AND t.kind='main' AND NOT t.history_only)",
            params![thread,key(session)?,self.project_id],|row|row.get(0))?)
    }

    pub(crate) fn user_threads(
        &self,
        session_id: &str,
    ) -> Result<Option<Vec<ThreadId>>, SqliteError> {
        self.user_threads_up_to(session_id, -1)
    }

    pub(crate) fn user_threads_up_to(
        &self,
        session_id: &str,
        limit: i64,
    ) -> Result<Option<Vec<ThreadId>>, SqliteError> {
        let mut stmt = self.connection.prepare_cached(
            "SELECT th.id FROM sessions s
             LEFT JOIN threads th ON th.session = s.id AND th.kind = 'main' AND NOT th.history_only
             WHERE s.project = ?1 AND s.id = ?2 ORDER BY th.ordinal LIMIT ?3",
        )?;
        let mut rows = stmt.query(params![self.project_id, canonical_uuid(session_id), limit])?;
        let mut threads: Option<Vec<ThreadId>> = None;
        while let Some(row) = rows.next()? {
            let ids = threads.get_or_insert_default();
            if let Some(id) = row.get::<_, Option<ThreadId>>(0)? {
                ids.push(id);
            }
        }
        Ok(threads)
    }

    /// user threads only, including named threads without messages. This
    /// reads each tip's timestamp, not the transcript or sibling activity.
    pub(crate) fn thread_summaries(
        &self,
        session_id: &str,
    ) -> Result<Vec<crate::ThreadSummary>, SqliteError> {
        validate_session_id(session_id)?;
        Ok(self
            .thread_directory_rows(Some(session_id))?
            .into_iter()
            .map(|(_, branch)| branch)
            .collect())
    }

    pub(crate) fn thread_directory_rows(
        &self,
        session_id: Option<&str>,
    ) -> Result<Vec<(String, crate::ThreadSummary)>, SqliteError> {
        self.directory(Some(&self.project_id), session_id)
    }

    fn directory(
        &self,
        project: Option<&str>,
        session_id: Option<&str>,
    ) -> Result<Vec<(String, crate::ThreadSummary)>, SqliteError> {
        // A nullable OR predicate would turn one workspace or session into a
        // full directory scan. Keep the two filtered forms indexable.
        let scope = match (project, session_id) {
            (Some(_), Some(_)) => "s.project = ?1 AND s.id = ?2 AND",
            (Some(_), None) => "s.project = ?1 AND",
            (None, _) => "",
        };
        // A LEFT JOIN on the activity entry makes SQLite read its JSON
        // despite the expression index. Scalar subqueries use the indexed
        // timestamps for the tip and the first owned entry.
        let mut stmt = self.connection.prepare_cached(&format!(
            "WITH child_activity AS (
                 SELECT parent, id AS child_id, MAX(last_seq) AS tip, SUM(turn = 'working') > 0 AS working FROM threads
                 WHERE kind = 'sub' AND session IN (SELECT s.id FROM sessions s WHERE {scope} TRUE) GROUP BY parent
             )
             SELECT th.id, th.parent, th.forked_at, head.entry_id,
                    th.label, th.archived, MAX(th.last_seq, COALESCE(child.tip, 0)),
                    COALESCE((SELECT CASE WHEN json_valid(e.entry) THEN json_extract(e.entry, '$.timestamp') END
                               FROM entries e INDEXED BY entries_directory
                               WHERE e.thread = CASE WHEN child.tip > th.last_seq THEN child.child_id ELSE th.id END
                                 AND e.seq = CASE WHEN child.tip > th.last_seq THEN child.tip ELSE th.last_seq END),
                        (SELECT CASE WHEN json_valid(first.entry) THEN json_extract(first.entry, '$.timestamp') END FROM entries first INDEXED BY entries_directory
                         WHERE first.thread = th.id AND first.seq=1),
                        CASE WHEN th.parent IS NOT NULL THEN NULL WHEN s.last_seq = 0 THEN s.updated_at
                             ELSE '1970-01-01T00:00:00Z' END),
                    s.id,
                    th.turn = 'working' OR COALESCE(child.working, 0)
             FROM threads th INDEXED BY threads_session
             JOIN session_activity s ON s.id = th.session
             LEFT JOIN child_activity child ON child.parent = th.id
             LEFT JOIN entries head INDEXED BY entries_directory ON head.thread = CASE WHEN th.last_seq = 0 THEN th.parent ELSE th.id END AND head.seq = CASE WHEN th.last_seq = 0 THEN th.forked_at ELSE th.last_seq END
             WHERE {scope} th.kind = 'main' AND NOT th.history_only ORDER BY s.id, th.ordinal",
        ))?;
        let mut rows = match (project, session_id) {
            (Some(project), Some(session)) => stmt.query(params![project, key(session)?])?,
            (Some(project), None) => stmt.query([project])?,
            (None, _) => stmt.query([])?,
        };
        let mut branches = Vec::new();
        while let Some(row) = rows.next()? {
            let parent = row
                .get::<_, Option<ThreadId>>(1)?
                .map(|parent| unsigned_column(row, 2).map(|at| (parent, at)))
                .transpose()?;
            let tag: Option<String> = row.get(4)?;
            validate_tag(tag.as_deref())?;
            let id = row.get(0)?;
            branches.push((
                row.get::<_, Uuid>(8)?.to_string(),
                crate::ThreadSummary {
                    id,
                    parent,
                    head: row.get::<_, Option<Uuid>>(3)?.map(|id| id.to_string()),
                    tag,
                    archived: row.get(5)?,
                    last_seq: unsigned_column(row, 6)?,
                    last_activity: activity_column(row, 7, id)?,
                    has_open_turn: row.get(9)?,
                },
            ));
        }
        Ok(branches)
    }

    /// Read one user thread's metadata, refusing foreign or sub-agent threads.
    pub(crate) fn thread_annotations(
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
    pub(crate) fn set_thread_tag(
        &self,
        session: &str,
        branch: ThreadId,
        tag: Option<&str>,
    ) -> Result<(), SqliteError> {
        validate_tag(tag)?;
        let (tx, id) = self.write(session)?;
        annotate_thread(&tx, id, branch, "label", &tag)?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn set_thread_archived(
        &self,
        session: &str,
        branch: ThreadId,
        archived: bool,
    ) -> Result<(), SqliteError> {
        let (tx, id) = self.write(session)?;
        annotate_thread(&tx, id, branch, "archived", &archived)?;
        tx.commit()?;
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
        Ok(self
            .project_entries(session, &Timeline::default())?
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

    fn ordered_entries(
        &self,
        session: Uuid,
    ) -> Result<Vec<(u64, ThreadId, LogEntry)>, SqliteError> {
        self.project_entries(session, &self.timeline)
    }

    fn project_entries(
        &self,
        session: Uuid,
        timeline: &Timeline,
    ) -> Result<Vec<(u64, ThreadId, LogEntry)>, SqliteError> {
        timeline.load(&self.connection, session)?;
        let selected = timeline.selected(session);
        let mut stmt = self.connection.prepare_cached(if selected.is_some() {
            &HISTORY_ENTRIES
        } else {
            "SELECT e.thread, e.entry, e.seq FROM threads t JOIN entries e ON e.thread=t.id WHERE t.session = ?1"
        })?;
        let mut rows = match selected {
            Some(thread) => stmt.query(params![session, thread])?,
            None => stmt.query([session])?,
        };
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

    pub(crate) fn thread_label(&self, id: ThreadId) -> Result<Option<String>, SqliteError> {
        Ok(self
            .connection
            .prepare_cached("SELECT label FROM threads WHERE id=?1")?
            .query_row([id], |row| row.get(0))?)
    }

    /// Stream one owner's entries through its local clock, including its runs.
    /// No order is promised. Returns the bytes of those same stored entries.
    pub(crate) fn visit_owned(
        &self,
        owner: ThreadId,
        upto: u64,
        mut visit: impl FnMut(u64, &LogEntry),
    ) -> Result<u64, SqliteError> {
        let mut stmt = self.connection.prepare_cached(&format!(
            "{OWNED} SELECT seq, entry FROM entries WHERE thread IN owned AND seq<=?2"
        ))?;
        let mut rows = stmt.query(params![owner, bound(upto)])?;
        let mut bytes = 0;
        while let Some(row) = rows.next()? {
            let text = row.get_ref(1)?.as_str().map_err(rusqlite::Error::from)?;
            bytes += u64::try_from(text.len()).expect("entry length fits in u64");
            visit(unsigned_column(row, 0)?, &parse_entry(text)?);
        }
        Ok(bytes)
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
        self.thread_rows(session, &self.timeline)
    }

    fn thread_rows(
        &self,
        session: Uuid,
        timeline: &Timeline,
    ) -> Result<Vec<ThreadRow>, SqliteError> {
        timeline.load(&self.connection, session)?;
        let selected = timeline.selected(session);
        let mut stmt = self.connection.prepare_cached(if selected.is_some() {
            &HISTORY_TIPS
        } else {
            "SELECT th.id, th.kind, th.agent, th.parent, th.forked_at, th.last_seq, e.entry_id, th.history_only, th.label, th.archived
             FROM threads th INDEXED BY threads_session
             LEFT JOIN entries e ON e.thread = CASE WHEN th.last_seq = 0 THEN th.parent ELSE th.id END AND e.seq = CASE WHEN th.last_seq = 0 THEN th.forked_at ELSE th.last_seq END
             WHERE th.session = ?1 ORDER BY th.ordinal"
        })?;
        let mut rows = match selected {
            Some(thread) => stmt.query(params![session, thread])?,
            None => stmt.query([session])?,
        };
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
            let parent = parent.map(|(owner, seq)| (owner, timeline.cursor(owner, seq)));
            let tip = unsigned_column(row, 5)?;
            let last_seq = if tip == 0 {
                parent.map_or(0, |p| p.1)
            } else {
                timeline.cursor(row.get(0)?, tip)
            };
            threads.push(ThreadRow {
                history_only: row.get(7)?,
                tag: row.get(8)?,
                archived: row.get(9)?,
                id: row.get(0)?,
                owner,
                parent,
                last_seq,
                last_entry_id: row
                    .get::<_, Option<Uuid>>(6)?
                    .map(|id| id.to_string())
                    .unwrap_or_default(),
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
        let Some((owner, local)) = self.timeline.address(seq) else {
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
                 FROM entries e WHERE entry_id = ?2 AND EXISTS (SELECT 1 FROM threads WHERE id=e.thread AND session=?1)",
                params![session, canonical_uuid(id)],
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
            .optional()?
            // Another writer may have committed since this view opened.
            // Those entries have no position in this writer's epoch.
            .filter(|located| located.seq != u64::MAX))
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
            if let Some((owner, seq)) = self.timeline.address(cursor)
                && let Some(text) = stmt
                    .query_row(params![owner, bound(seq)], |r| r.get::<_, String>(0))
                    .optional()?
            {
                entries.push(parse_entry(&text)?);
            }
        }
        Ok(entries)
    }

    /// Reads under the same snapshot as the directory. Count from the
    /// partial index, fetching bodies only up to the first usable text.
    pub(crate) fn thread_previews(
        &self,
        directory: &[crate::HostListingRow],
        attached: &[String],
        cancel: &dyn Fn() -> bool,
    ) -> Result<Vec<crate::ThreadPreview>, SqliteError> {
        let mut count = self.connection.prepare_cached(
            "SELECT count(*) FROM entries INDEXED BY entries_prompts WHERE thread=?1 AND type='user'",
        )?;
        let mut prompts = self.connection.prepare_cached(
            "SELECT entry FROM entries INDEXED BY entries_prompts WHERE thread=?1 AND type='user' ORDER BY seq",
        )?;
        let mut goals = self.connection.prepare_cached(&format!(
            "SELECT entry FROM entries WHERE thread=?1 AND {} AND type='goal_change' ORDER BY seq",
            *STATE
        ))?;
        // The parent clock is local. Return a durable message ID so a client
        // never has to translate it into a cursor through inherited history.
        let mut anchor = self.connection.prepare_cached(
            "SELECT entry_id FROM entries WHERE thread=?1 AND seq<=?2
             AND type IN ('user','assistant') ORDER BY seq DESC LIMIT 1",
        )?;
        let mut previews = Vec::new();
        for (project, session, threads) in directory {
            let metadata = &session.metadata;
            if project != &self.project_id && !attached.contains(&metadata.session_id) {
                continue;
            }
            'threads: for thread in threads {
                if cancel() {
                    return Ok(Vec::new());
                }
                let prompt_count =
                    usize::try_from(count.query_row([thread.id], |r| unsigned_column(r, 0))?)
                        .map_err(|_| SqliteError::Invalid("prompt count exceeds memory".into()))?;
                let mut first_prompt = None;
                for statement in [&mut prompts, &mut goals] {
                    let mut rows = statement.query([thread.id])?;
                    while let Some(row) = rows.next()? {
                        if cancel() {
                            return Ok(Vec::new());
                        }
                        // A damaged prompt must not hide healthy siblings or
                        // cause a later prompt to stand in for the first.
                        let Ok(entry) = parse_entry(&row.get::<_, String>(0)?) else {
                            continue 'threads;
                        };
                        let text = match entry.entry {
                            crate::LogEntryKind::Message { message } => {
                                crate::prompt_history::extract_user_prompt_text(&message)
                            }
                            crate::LogEntryKind::GoalChange { goal: Some(goal) } => {
                                Some(goal.objective)
                            }
                            _ => None,
                        };
                        if let Some(text) = text
                            && !text.trim().is_empty()
                        {
                            first_prompt = Some(text.trim().to_owned());
                            break;
                        }
                    }
                    if first_prompt.is_some() {
                        break;
                    }
                }
                // The original session UUID preserves the legacy name's
                // timestamp. A fork has its own UUID even before its first entry.
                let created_at = if thread.parent.is_some() {
                    crate::session_created_at(&thread.id.to_string())
                } else {
                    crate::session_created_at(&metadata.session_id)
                };
                previews.push(crate::ThreadPreview {
                    session_id: metadata.session_id.clone(),
                    thread: thread.id,
                    created_at: created_at.unwrap_or(thread.last_activity),
                    prompt_count,
                    first_prompt,
                    fork_message: match thread.parent {
                        Some((parent, at)) => anchor
                            .query_row(params![parent, bound(at)], |r| r.get::<_, Uuid>(0))
                            .optional()?
                            .map(|id| id.to_string()),
                        None => None,
                    },
                });
            }
        }
        Ok(previews)
    }

    /// Read prompt text at one snapshot, in project/name order and newest
    /// entry first within each thread. Unreadable sessions are skipped and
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
            "SELECT project, id, updated_at FROM session_activity
             {scope} ORDER BY project, id",
        ))?;
        // A reverse index walk gives the stable tie order. Only the
        // collector knows the effective time of an undated entry.
        let mut inputs = self.connection.prepare_cached(
            "SELECT entry FROM entries INDEXED BY entries_prompts
             WHERE thread IN (SELECT id FROM threads WHERE session=?1 AND kind='main')
               AND type='user' ORDER BY thread DESC, seq DESC",
        )?;
        let mut sessions = statement.query(rusqlite::params_from_iter(
            (!all).then_some(&self.project_id),
        ))?;
        while let Some(row) = sessions.next()? {
            if cancel() {
                return Ok(());
            }
            let project = row.get::<_, String>(0)?;
            let session = row.get::<_, Uuid>(1)?;
            let updated_at = time_column(row, 2);
            let mut rows = inputs.query([session])?;
            let mut prompts = updated_at.map_err(SqliteError::from).map(|at| {
                (
                    crate::persistence::parse_session_id_created_at(&session.to_string())
                        .unwrap_or(at),
                    Vec::new(),
                )
            });
            while let Some(row) = rows.next()? {
                if cancel() {
                    return Ok(());
                }
                if let Ok((fallback, batch)) = &mut prompts {
                    match row
                        .get_ref(0)
                        .and_then(|value| value.as_str().map_err(Into::into))
                        .map_err(SqliteError::from)
                        .and_then(parse_entry)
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
        let selected = self.timeline.selected(session);
        let mut statement = self.connection.prepare_cached(if selected.is_some() {
            "SELECT thread,id,kind,body FROM pending WHERE thread IN (
                SELECT id FROM threads WHERE id=?2 AND session=?1
                UNION ALL SELECT id FROM threads INDEXED BY threads_runs
                WHERE parent=?2 AND kind='sub' AND session=?1) ORDER BY rowid"
        } else {
            "SELECT thread, id, kind, body FROM pending WHERE thread IN (SELECT id FROM threads WHERE session = ?1) ORDER BY rowid"
        })?;
        let rows = match selected {
            Some(thread) => statement.query(params![session, thread])?,
            None => statement.query([session])?,
        };
        let rows = rows.mapped(|row| {
            let pending = PendingRow {
                id: row.get::<_, Uuid>(1)?.to_string(),
                kind: row.get(2)?,
                body: row.get(3)?,
            };
            Ok((row.get(0)?, pending))
        });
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
            params![thread, canonical_uuid(id), session],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// The highest task ID allocated for a user thread and its agents.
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

    // A previous launch may have fallen out of model context at compaction.
    // Only the owning thread's results count: forks can reuse task numbers.
    pub(crate) fn task_reported(&self, thread: ThreadId, id: usize) -> Result<bool, SqliteError> {
        Ok(self
            .connection
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM entries WHERE thread=?1 AND type='tool_result'
               AND json_extract(entry,'$.message.details.kind')='bash'
               AND json_extract(entry,'$.message.details.task_id')=?2)",
            )?
            .query_row(
                params![thread, signed(u64::try_from(id).unwrap_or(u64::MAX))?],
                |row| row.get(0),
            )?)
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
        let selected = self.timeline.selected(session);
        let mut statement = self.connection.prepare_cached(if selected.is_some() {
            "SELECT th.id, th.turn='working' FROM threads th INDEXED BY threads_runs
              WHERE th.session=?1 AND th.parent=?2 AND th.kind='sub' AND (
                th.turn<>'idle' OR EXISTS (SELECT 1 FROM tasks t WHERE t.thread=th.id)
                OR EXISTS (SELECT 1 FROM pending p WHERE p.thread=th.id))
              ORDER BY th.ordinal"
        } else {
            SUB_THREADS_WITH_WORK_SQL
        })?;
        let rows = match selected {
            Some(thread) => statement.query(params![session, thread])?,
            None => statement.query([session])?,
        };
        let rows = rows.mapped(|row| Ok((row.get(0)?, row.get(1)?)));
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
            "SELECT 'pending ' || hex(thread) || ' ' || hex(id) || ' ' || kind || ' ' || body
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
    fn session(&self, session_id: &str) -> Result<Option<Uuid>, SqliteError> {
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
    fn write(&self, session_id: &str) -> Result<(rusqlite::Transaction<'_>, Uuid), SqliteError> {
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
    // Doctor must inspect a pre-upgrade store without migrating it.
    let binary = MIGRATIONS.len() - pending_migrations(&connection)?.len() >= 14;
    let address = if binary { "s.id" } else { "s.name" };
    let mut statement = connection.prepare(&format!(
        "SELECT s.project, {address}, th.agent, t.id, t.call_id, t.command, t.pid,
                t.process_start, t.output_path, t.exit_path, t.started_at
         FROM tasks t JOIN threads th ON th.id = t.thread
         JOIN sessions s ON s.id = th.session
         ORDER BY s.project, {address}, t.id, t.thread",
    ))?;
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
        let session = if binary {
            row.get::<_, Uuid>(1)?.to_string()
        } else {
            row.get(1)?
        };
        Ok((row.get(0)?, session, task))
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
    // lineage's: a build of a thread whose migration of the same number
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

pub(crate) fn migration_uuid(created: Option<DateTime<Utc>>) -> uuid::Uuid {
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
        if applied == 14 {
            binary::upgrade(&tx, sql)?;
        } else {
            tx.execute_batch(sql)?;
        }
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
/// the thread it belongs to: the user thread the agent's writer is on,
/// or a sub-agent's run on the thread its writer is on. Run inside the
/// caller's write transaction.
fn owner_thread(
    connection: &Connection,
    session: Uuid,
    owner: (AgentId, ThreadId),
) -> Result<Option<ThreadId>, SqliteError> {
    let (agent, thread) = owner;
    let (kind, number) = thread_kind(agent);
    let found = connection.query_row(
        "SELECT id FROM threads WHERE id = ?2 AND session = ?1 AND kind = ?3
           AND agent IS ?4 AND NOT history_only
           AND (kind != 'sub' OR NOT EXISTS
               (SELECT 1 FROM threads p WHERE p.id = threads.parent AND p.history_only))",
        params![
            session,
            thread,
            kind,
            number.map(limit_integer).transpose()?
        ],
        |row| row.get(0),
    );
    Ok(found.optional()?)
}

/// A command recorded without a preceding allocation also reserves its
/// number. A sub-agent draws from its spawning Main, not the fork parent
/// of a user thread.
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
    session: Uuid,
    owner: (AgentId, ThreadId),
    row: &PendingRow,
) -> Result<Option<ThreadId>, SqliteError> {
    let delivered: bool = connection.query_row(
        "SELECT EXISTS (SELECT 1 FROM entries e JOIN threads t ON e.thread=t.id WHERE t.session = ?1 AND e.entry_id = ?2)",
        params![session, key(&row.id)?],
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
        params![thread, key(&row.id)?, row.kind, row.body],
        |row| row.get(0),
    )?;
    Ok(Some(saved))
}

pub(crate) fn check_directory(path: &Path) -> Result<(), SqliteError> {
    if !path.is_absolute() || !path.is_dir() {
        return Err(SqliteError::Invalid(format!(
            "working directory unavailable: {}",
            path.display()
        )));
    }
    Ok(())
}

pub(crate) fn canonical_uuid(value: &str) -> Option<Uuid> {
    Uuid::try_parse(value).ok().filter(|id| {
        id.get_version() == Some(uuid::Version::SortRand)
            && id.get_variant() == uuid::Variant::RFC4122
            && id.as_hyphenated().encode_lower(&mut Uuid::encode_buffer()) == value
    })
}

fn key(value: &str) -> Result<Uuid, SqliteError> {
    canonical_uuid(value)
        .ok_or_else(|| SqliteError::Invalid(format!("expected UUIDv7, got {value:?}")))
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

// A fork with no dated work of its own starts at its creation time,
// never the date of the inherited entry it happens to continue from.
fn activity_column(
    row: &rusqlite::Row<'_>,
    index: usize,
    id: ThreadId,
) -> rusqlite::Result<DateTime<Utc>> {
    if row.get_ref(index)? == rusqlite::types::ValueRef::Null {
        return Ok(crate::session_created_at(&id.to_string()).unwrap_or_default());
    }
    time_column(row, index)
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

fn metadata_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<(Uuid, SessionMetadata)> {
    let id: Uuid = row.get(0)?;
    Ok((
        id,
        SessionMetadata {
            id: id.to_string(),
            last_seq: unsigned_column(row, 1)?,
            updated_at: time_column(row, 2)?,
        },
    ))
}

/// The row id of a stored session.
fn session_row(
    connection: &Connection,
    project_id: &str,
    session_id: &str,
) -> Result<Option<Uuid>, SqliteError> {
    Ok(connection
        .query_row(
            "SELECT id FROM sessions WHERE project = ?1 AND id = ?2",
            params![project_id, canonical_uuid(session_id)],
            |row| row.get(0),
        )
        .optional()?)
}

/// A stored session with its row id.
fn stored_session(
    connection: &Connection,
    project_id: &str,
    session_id: &str,
) -> Result<Option<(Uuid, SessionMetadata)>, SqliteError> {
    Ok(connection
        .query_row(
            "SELECT id, last_seq, updated_at FROM session_activity
             WHERE project = ?1 AND id = ?2",
            params![project_id, canonical_uuid(session_id)],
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

fn annotate_thread(
    tx: &Connection,
    session: Uuid,
    branch: ThreadId,
    column: &str,
    value: &dyn rusqlite::ToSql,
) -> Result<(), SqliteError> {
    let changed = tx.execute(
        &format!(
            "UPDATE threads SET {column} = ?3
                      WHERE session = ?1 AND id = ?2 AND kind = 'main' AND NOT history_only"
        ),
        params![session, branch, value],
    )?;
    if changed == 0 {
        return Err(SqliteError::Invalid(format!(
            "session {:?} has no branch {branch}",
            session
        )));
    }
    Ok(())
}

impl Write<'_> {
    /// Name a user thread, including one created by this transaction.
    #[cfg(test)]
    pub(crate) fn set_thread_tag(
        &self,
        branch: ThreadId,
        tag: Option<&str>,
    ) -> Result<(), SqliteError> {
        validate_tag(tag)?;
        annotate_thread(&self.tx, self.session, branch, "label", &tag)
    }

    /// Archive a user thread, including one created by this transaction.
    #[cfg(test)]
    pub(crate) fn set_thread_archived(
        &self,
        branch: ThreadId,
        archived: bool,
    ) -> Result<(), SqliteError> {
        annotate_thread(&self.tx, self.session, branch, "archived", &archived)
    }

    /// Create a user thread that continues from no entry: the first
    /// thread of a session. It holds no entry yet.
    #[cfg(test)]
    pub(crate) fn root(&self) -> Result<ThreadId, SqliteError> {
        self.root_in(&std::env::current_dir()?, ThreadId::now_v7())
    }

    pub(crate) fn root_in(&self, path: &Path, id: ThreadId) -> Result<ThreadId, SqliteError> {
        check_directory(path)?;
        self.tx.execute(
            "INSERT INTO threads (id, ordinal, session, kind, last_seq, label, working_directory) VALUES (?3, (SELECT COALESCE(MAX(ordinal),0)+1 FROM threads WHERE session=?1), ?1, 'main', 0, ?2, ?4)",
            params![self.session, self.initial_tag,id,path.as_os_str().as_bytes()],
        )?;
        self.changes.borrow_mut().root = Some(id);
        Ok(id)
    }

    /// The source supplies the directory and must still be selectable.
    /// The entry at `at` supplies the ancestry and may belong to a hidden thread.
    pub(crate) fn fork_from(
        &self,
        source: ThreadId,
        thread: ThreadId,
        at: u64,
    ) -> Result<ThreadId, SqliteError> {
        self.start_thread(AgentId::Main, source, thread, at)
    }

    #[cfg(test)]
    fn fork(&self, thread: ThreadId, at: u64) -> Result<ThreadId, SqliteError> {
        self.fork_from(thread, thread, at)
    }

    /// Create the thread of a run of sub-agent `agent`, spawned at the
    /// entry at position `at` of `thread`. It holds no entry yet.
    pub(crate) fn start_run(
        &self,
        agent: usize,
        thread: ThreadId,
        at: u64,
    ) -> Result<ThreadId, SqliteError> {
        self.start_thread(AgentId::Sub(agent), thread, thread, at)
    }

    /// An empty thread of `owner` ends where it starts. One whose fork
    /// point is not an entry of `thread` in this session is refused.
    fn start_thread(
        &self,
        owner: AgentId,
        source: ThreadId,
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
                "INSERT INTO threads (id, ordinal, session, kind, agent, parent, forked_at, last_seq, working_directory)
                 SELECT ?6, (SELECT COALESCE(MAX(ordinal),0)+1 FROM threads WHERE session=?3), t.session, ?1, ?2, e.thread, e.seq, 0,
                        CASE WHEN ?1='main' THEN src.working_directory END
                 FROM entries e JOIN threads t ON t.id=e.thread
                 JOIN threads src ON src.id=?7 AND src.session=t.session
                 WHERE t.session = ?3 AND e.seq = ?4 AND e.thread = ?5
                   AND NOT src.history_only AND (?1 != 'main' OR src.kind='main')",
            )?
            .execute(params![kind, agent, self.session, integer(local)?, thread, id, source])?;
        if started != 1 {
            return Err(SqliteError::Invalid(format!(
                "session {:?} cannot start a thread from {source} at position {at} of thread {thread}",
                self.metadata.id
            )));
        }
        if owner != AgentId::Main {
            self.changes.borrow_mut().children.push(id);
        }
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
               AND NOT history_only
               AND (kind != 'sub' OR NOT EXISTS
                   (SELECT 1 FROM threads p WHERE p.id = threads.parent AND p.history_only))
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
            retire_pending.execute(params![thread, key(&entry.id)?])?;
            let row = params![at, thread, key(&entry.id)?, row_type(entry)?, text];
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
        self.timeline.commit(self.changes.into_inner());
        Ok(self.metadata)
    }
}

const INSERT_ENTRY: &str = "INSERT INTO entries (seq, thread, entry_id, type, entry)
     VALUES (?1, ?2, ?3, ?4, ?5)";

/// Number a user thread and its own agents together. The clock is
/// independent of other writers and of the reader's history projection.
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
/// a thread that continues from the parent: a thread or a sub-agent's
/// run.
///
/// The system prompt stays the first thread's last entry until a
/// entry follows it, whatever meta entries are filed beside it. So the
/// first entry after the prompt continues the first thread, and a
/// later one that starts over at the prompt is a thread.
fn place(
    connection: &Connection,
    session: Uuid,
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
            let found = find.query_row(params![session, key(parent)?], |row| {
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
    session: Uuid,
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
        let row = params![seq, thread, key(&entry.id)?, row_type(entry)?, text];
        insert(&mut insert_entry, row, &metadata, entry)?;
        if threads::ends_thread(entry.thread, position) {
            continue_thread.execute(params![thread, seq])?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests;

mod deletion;
pub use deletion::Deletion;
