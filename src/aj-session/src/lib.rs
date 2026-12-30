//! Stored session state for `aj`.
//!
//! `aj-session` owns sessions as they are stored: append-only entries in
//! one SQLite database, with threads and sub-agents. The entry format
//! (`LogEntry`, `LogEntryKind`) is `aj-session-format`' and is re-exported here.
//! The modules:
//!
//! - [`log`] owns `ThreadLog`, the handle of one open session: its
//!   thread-bound append API and the read-only `ThreadHistory` used to build
//!   inference requests. The writer holds thread indexes, not stored entries.
//! - `sqlite` is the store: the schema, its migrations, and every query
//!   and transaction. Nothing outside this crate sees it.
//! - `threads` files entries into threads in memory, by the rule
//!   the store files them by.
//! - [`journal`] is the one writer of a hosted session. It commits an
//!   event's entries before the event is published.
//! - `pending` is the accepted input and the task notifications an agent has
//!   not taken yet, `tasks` the background commands recorded as running,
//!   and `turn` whether an agent's turn was working when its host ended.
//! - [`persistence`] discovers a project's sessions
//!   (`ProjectSessions`) and surfaces metadata for session
//!   listing.
//! - [`compaction`] is the pure planning library for context
//!   compaction: token estimation, cut-point selection, summary
//!   prompt templates, and file-op extraction over log entries.
//! - [`repair`] finds the tool calls an interrupted turn left without a
//!   result. Recovery writes belong to the application.
//! - [`stats`] is the digest behind a session-info view, [`prompt_history`]
//!   the prompts a user submitted, and [`tag`] the rules for a label.
//! - [`lock`] is the advisory single-writer lock a host takes while it
//!   holds a session live.
//! - [`id`] is the session-id grammar, which is what makes an id that
//!   arrives from off-process safe to turn into a path.
//! - `jsonl` is the format a session is exported to and imported from.
//!   `legacy` is everything that deals with session files from before the
//!   database that were never imported.

pub mod branches;
pub mod compaction;
pub mod id;
pub mod journal;
mod jsonl;
mod legacy;
pub mod lock;
pub mod log;
pub mod persistence;
pub mod prompt_history;
pub mod repair;
mod sqlite;
pub use sqlite::Deletion;
pub mod stats;
pub mod tag;
mod tasks;
mod threads;
mod tool_details;
mod turn;

pub use branches::{ThreadId, ThreadSummary};
pub use compaction::{
    CompactionDetails, CompactionPlan, ContextEstimate, estimate_context_tokens,
    prepare_compaction, should_compact,
};
pub use id::is_valid_session_id;
pub use journal::{Committed, Journal, JournalGuard};
pub use lock::{LockHolder, WriterLock};
pub use log::LogWriter;
#[cfg(any(test, feature = "test-support"))]
pub use log::test_support::{fail_sqlite_commits, jsonl_session, lock_database};
pub use log::{
    ClientBlock, ContextFileRecord, ContextSkillRecord, DISPLAY_TAIL, Entries, EntryId, EntryRef,
    Found, GoalRecord, GoalUsage, LeftSubAgent, LogEntry, LogEntryKind, LogSnapshot, Page,
    PersistenceFailure, PersistenceFailureSender, PlacedEntry, RecordedSettings, SessionContext,
    SessionEnvError, SessionError, ThreadHistory, ThreadInfo, ThreadKind, ThreadLog, ThreadRead,
    UnknownThread, ViewStart, WorkClock, tokens_spent, validate_session_env,
};
pub use persistence::{
    HostListingRow, ProjectSessions, SessionListing, SessionMetadata, ThreadPreview,
};
pub use persistence::{newest_session_first, parse_session_id_created_at as session_created_at};
pub use prompt_history::PromptEntry;
pub use repair::{turn_unanswered, unanswered_spawns, unanswered_tool_calls};
pub use stats::{PredecessorUsage, SessionStats, UsageBucket};
pub use tag::{MAX_TAG_BYTES, TagError, normalize_tag};
pub use tool_details::{compact_tool_details, resolve_tool_details};

mod pending;
pub use jsonl::read_jsonl;
pub use legacy::{MigrationReport, MigrationResult, migrate_all_jsonl};
pub use tasks::TaskRecord;
pub use turn::TurnState;
