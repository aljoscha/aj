//! A session's writer and the reads of its store.
//!
//! Every opened session lives in SQLite. JSONL files must be imported explicitly.
//!
//! [`SessionLog`] is the one object a host writes a session through. It
//! holds no entry of the stored session. It holds what it needs to write:
//! the session's threads with their fork points and last entries, the
//! entry the main agent is at, the session's last position, and the
//! draft the main agent is on, if any. Beside its write connection (see
//! [`StoreHandle`]) it holds the small state of the threads this host
//! runs: whether a turn is open and what waits for an agent (see
//! [`Held`]).
//!
//! # Reads
//!
//! Everything else is read from the store when it is wanted, into a
//! value the caller uses and drops:
//!
//! - [`ThreadRead`]: what an agent's transcript is built from, only the
//!   state at an entry (settings, goal, environment), the whole session,
//!   for the tree, the totals and an export, or what a client is given at
//!   an attach and as a page.
//! - [`SessionLog::find`]: one entry by id.
//!
//! A [`ThreadRead`] is planned under the log lock from the threads and
//! runs on a connection of its own, so a caller runs it off the async
//! threads. [`ThreadRead::read`] returns a [`LogSnapshot`], which answers
//! the questions about entries. A branch is read by its threads:
//! the selected one, then each one it continues from up to the fork
//! point.
//!
//! # Drafts
//!
//! A new session's framing, settings, label and archive marker wait in
//! [`Draft`] until its first durable action. That action commits them and
//! creates original Main in one transaction. Draft entries have no stored
//! position, and abandoning the session leaves nothing in the database.
//!
//! Fork drafts belong to the host, not this writer. [`SessionLog::fork_branch`]
//! commits a new owner and its initial entries or pending input together.
//! Even a fork at a thread's tip creates a distinct owner. A stored thread
//! can have pending input before it has any entries of its own.
//!
//! # Which thread a reopen is on
//!
//! Nothing stores which main thread is selected. A reopen lands on the
//! first user thread in creation order, including
//! when it has no messages yet. Fork activity and pending inputs do not
//! change that default. Other branches are opened explicitly.
//!
//! The log names the thread each entry goes to: the one the main agent
//! is on, a sub-agent's run, or one it creates in the same transaction.
//! The store assigns the position and the log moves the thread's end
//! from that answer. An entry's `parent_id` names the entry before it in
//! its thread. It does not decide where an entry is filed or read. It is
//! what "branch before this message" resolves the earlier entry by (see
//! [`Found::parent_id`]), and the JSONL export carries it.
//!
//! A write that finds the database busy has changed nothing. It returns an
//! error [`SessionError::is_busy`] recognizes and leaves the log
//! writable. Any other failed append fuses the log.
//!
//! [`ThreadHistory`] is one agent's entries on a branch in order, as
//! [`LogSnapshot::linearize`] yields them. It carries the materialized
//! [`AgentMessage`] entries and a small set of helpers (`messages`,
//! `settings`, etc.) a host reads an agent's transcript and state from.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::{fs, path::PathBuf, sync::Arc};

use aj_agent::events::{AgentId, AgentSettings};
use aj_agent::goal::GoalStatus;
use aj_agent::message::{AgentMessage, NotificationPresenter};
use aj_models::types::Message;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::ThreadId;

pub use aj_session_format::{
    ContextFileRecord, ContextSkillRecord, Entries, EntryId, GoalRecord, GoalUsage, LogEntry,
    LogEntryKind, Page, PlacedEntry, SessionContext, ThreadInfo, ThreadKind, ViewStart, WorkClock,
    tokens_spent,
};

use crate::sqlite::SqliteError;
use crate::tool_details::{compact_message, expand_message};

#[derive(Debug, Error)]
pub enum SessionError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    /// The first persistence failure permanently fused this live log.
    #[error("session log write failed: {0}")]
    WriteFailed(#[from] PersistenceFailure),
    #[error("JSON parsing error: {0}")]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Sqlite(#[from] crate::sqlite::SqliteError),
    #[error("session {0} is in use; close it before migrating")]
    MigrationBusy(String),
    #[error("session migration conflict: {0}")]
    MigrationConflict(String),
    #[error("{0}")]
    DeletionConflict(String),
    #[error("session log is corrupt: {0}")]
    Corrupt(String),
    #[error("invalid append to session log: {0}")]
    InvalidAppend(String),
    #[error("invalid head: {0}")]
    InvalidHead(String),
    /// The id does not satisfy the store's grammar ([`crate::id`]), so it
    /// could not name a log in this store and is never turned into a path.
    #[error("{0:?} is not a session id")]
    InvalidSessionId(String),
    /// The final line of a JSONL session file is damaged in a way that
    /// has no unique safe repair, so the file was not imported and every
    /// byte of it is as it was. The message is the user-facing refusal.
    /// `reason` names the specific shape for diagnostics.
    #[error(
        "AJ could not safely recover this session automatically ({reason}). \
         The session log was left unchanged."
    )]
    UnsafeTail { reason: String },
    #[error("session {0} is not in the session database")]
    NotStored(String),
    /// The session's journal was closed: its owner let the session go, so
    /// nothing was written.
    #[error("the session is closed")]
    Closed,
}

impl SessionError {
    /// Whether another connection held the session database for longer
    /// than a write waits. Nothing was written and the log is not fused,
    /// so the caller can try again. Every write of a session answers this
    /// the same way: an append, pending work, a task record and the turn
    /// state.
    pub fn is_busy(&self) -> bool {
        matches!(self, Self::Sqlite(error) if error.is_busy())
    }

    /// Whether the error says this writer can no longer write its session:
    /// its log is fused. Any other error is about the one thing asked for.
    pub fn ends_the_writer(&self) -> bool {
        matches!(self, Self::WriteFailed(_))
    }

    /// The terminal persistence failure carried by this error, when any.
    pub fn persistence_failure(&self) -> Option<&PersistenceFailure> {
        match self {
            Self::WriteFailed(failure) => Some(failure),
            _ => None,
        }
    }
}

/// The first failed write that made one live session log unsafe to write.
/// The store held the session before it: a write that would have created
/// the session fails its action and fuses nothing.
///
/// Clones share the original `std::io::Error`, so the caller of the failed
/// write and the session's driver can report the same failure without
/// reopening or retrying the write.
#[derive(Clone, Debug)]
pub struct PersistenceFailure(Arc<std::io::Error>);

impl PartialEq for PersistenceFailure {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for PersistenceFailure {}

impl PersistenceFailure {
    fn new(error: std::io::Error) -> Self {
        Self(Arc::new(error))
    }

    pub fn kind(&self) -> std::io::ErrorKind {
        self.0.kind()
    }
}

impl std::fmt::Display for PersistenceFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for PersistenceFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&*self.0)
    }
}

/// The sending half of one hosted session's first-write-failure signal. The
/// writer fires it exactly once when it stops, so the owning driver learns of a
/// failure whether the writer was a foreground turn or a detached task.
pub type PersistenceFailureSender = tokio::sync::oneshot::Sender<PersistenceFailure>;

#[derive(Debug)]
enum WriteState {
    Writable,
    Closed,
    WriteFailed(PersistenceFailure),
}

/// Why a session environment map cannot be recorded or executed.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum SessionEnvError {
    #[error("environment key {key:?} is empty")]
    EmptyKey { key: String },
    #[error("environment key {key:?} contains '='")]
    KeyContainsEquals { key: String },
    #[error("environment key {key:?} contains NUL")]
    KeyContainsNul { key: String },
    #[error("environment value for key {key:?} contains NUL")]
    ValueContainsNul { key: String },
}

/// Validate the portable syntax of one complete session environment map.
///
/// Keys compare exactly and case-sensitively. Collisions with inherited or
/// fixed tool environment entries are legal because the layering boundary,
/// rather than validation, decides which value a child receives.
pub fn validate_session_env(env: &BTreeMap<String, String>) -> Result<(), SessionEnvError> {
    for (key, value) in env {
        if key.is_empty() {
            return Err(SessionEnvError::EmptyKey { key: key.clone() });
        }
        if key.contains('=') {
            return Err(SessionEnvError::KeyContainsEquals { key: key.clone() });
        }
        if key.contains('\0') {
            return Err(SessionEnvError::KeyContainsNul { key: key.clone() });
        }
        if value.contains('\0') {
            return Err(SessionEnvError::ValueContainsNul { key: key.clone() });
        }
    }
    Ok(())
}

pub(crate) fn validate_recorded_system_prompt(
    order: &[EntryId],
    entries: &HashMap<EntryId, LogEntry>,
) -> Result<(), SessionError> {
    let prompts: Vec<(usize, &LogEntry)> = order
        .iter()
        .enumerate()
        .filter_map(|(index, id)| {
            let entry = entries.get(id)?;
            matches!(entry.entry, LogEntryKind::SystemPrompt { .. }).then_some((index, entry))
        })
        .collect();
    if prompts.is_empty() {
        return Ok(());
    }
    let [(index, prompt)] = prompts.as_slice() else {
        return Err(SessionError::Corrupt(
            "session log contains more than one system_prompt creation entry".to_string(),
        ));
    };
    let valid = *index == 0
        && prompt.thread == ThreadKind::Meta
        && prompt.agent_id.is_none()
        && prompt.parent_id.is_none();
    if !valid {
        return Err(SessionError::Corrupt(
            "system_prompt must be the single root meta entry".to_string(),
        ));
    }
    Ok(())
}

pub(crate) fn validate_recorded_session_env(
    order: &[EntryId],
    entries: &HashMap<EntryId, LogEntry>,
) -> Result<(), SessionError> {
    // Validate every map before importing, including branch edits.
    for entry in entries.values() {
        if let LogEntryKind::EnvChange { env } = &entry.entry {
            validate_session_env(env)
                .map_err(|err| SessionError::Corrupt(format!("invalid env_change: {err}")))?;
            if entry.agent_id.is_some() || entry.thread == ThreadKind::Sub {
                return Err(SessionError::Corrupt(
                    "env_change must be user state or legacy meta creation metadata".to_string(),
                ));
            }
        }
    }
    let env_entries: Vec<(usize, &LogEntry)> = order
        .iter()
        .enumerate()
        .filter_map(|(index, id)| {
            let entry = entries.get(id)?;
            (entry.thread == ThreadKind::Meta
                && matches!(entry.entry, LogEntryKind::EnvChange { .. }))
            .then_some((index, entry))
        })
        .collect();
    let Some((index, entry)) = env_entries.first().copied() else {
        return Ok(());
    };
    if env_entries.len() != 1 {
        return Err(SessionError::Corrupt(
            "session log contains more than one env_change creation entry".to_string(),
        ));
    }
    let Some(root_id) = order.first() else {
        return Err(SessionError::Corrupt(
            "env_change exists without a system-prompt root".to_string(),
        ));
    };
    let Some(root) = entries.get(root_id) else {
        return Err(SessionError::Corrupt(
            "env_change root is missing from the entry map".to_string(),
        ));
    };
    let layout_is_valid = index == 1
        && root.thread == ThreadKind::Meta
        && root.agent_id.is_none()
        && root.parent_id.is_none()
        && matches!(root.entry, LogEntryKind::SystemPrompt { .. })
        && entry.thread == ThreadKind::Meta
        && entry.agent_id.is_none()
        && entry.parent_id.as_ref() == Some(root_id);
    if !layout_is_valid {
        return Err(SessionError::Corrupt(
            "env_change must be the single root-parented meta entry immediately after the system prompt"
                .to_string(),
        ));
    }
    let has_session_start = order[index + 1..]
        .iter()
        .filter_map(|id| entries.get(id))
        .any(|entry| entry.entry.is_work());
    if !has_session_start {
        return Err(SessionError::Corrupt(
            "env_change must be followed by an entry that starts the session".to_string(),
        ));
    }
    Ok(())
}

/// Position and id of one log entry.
///
/// `seq` is a one-based cursor in the current log epoch. Zero means
/// nothing has been appended. Only the identity survives reopening.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EntryRef {
    pub seq: u64,
    pub id: EntryId,
}

impl EntryRef {
    /// Whether the store holds the entry. One that joined a draft has no
    /// position, and no client is given it until the draft is created.
    pub fn is_stored(&self) -> bool {
        self.seq != 0
    }
}

/// Session settings recorded on one linearized path, extracted by
/// [`ThreadHistory::settings`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionSettings {
    /// Last (provider, model_id) recorded on this path. Model changes,
    /// assistant messages, and sub-agent spawn snapshots each replace it
    /// in path order.
    pub model: Option<(String, String)>,
    /// Last recorded Oracle (provider, model_id). Absence means nothing recorded.
    pub oracle_model: Option<(String, String)>,
    /// Last recorded Oracle effort. Absence is distinct from explicit "off".
    pub oracle_thinking: Option<String>,
    /// Last recorded Oracle speed. Absence means nothing recorded.
    pub oracle_speed: Option<String>,
    /// Last recorded Oracle verbosity. "default" pins the server default.
    pub oracle_verbosity: Option<String>,
    /// Session-wide provider account pins folded on the user path. An absent
    /// provider uses its default, an empty label pins its unnamed account, and
    /// other labels are exact pins. Logs without account entries yield no pins.
    pub accounts: BTreeMap<String, String>,
    /// Last recorded thinking level string, from the most recent
    /// [`LogEntryKind::ThinkingChange`] entry. `None` means
    /// "nothing recorded" (inherit the current default) — distinct
    /// from `Some("off")`.
    pub thinking: Option<String>,
    /// Last recorded speed string, from the most recent
    /// [`LogEntryKind::SpeedChange`] entry. `None` means
    /// "nothing recorded".
    pub speed: Option<String>,
    /// Last recorded verbosity string, from the most recent
    /// [`LogEntryKind::VerbosityChange`] entry. `None` means
    /// "nothing recorded" (inherit the current default) — distinct
    /// from `Some("default")`, which pins the server default.
    pub verbosity: Option<String>,
}

impl SessionSettings {
    /// Project only recorded Oracle choices onto the ordinary settings axes.
    pub fn oracle(&self) -> Self {
        Self {
            model: self.oracle_model.clone(),
            thinking: self.oracle_thinking.clone(),
            speed: self.speed.clone(),
            verbosity: self.oracle_verbosity.clone(),
            ..Default::default()
        }
    }

    /// Fold one recorded entry in path order, without resolving runtime defaults.
    /// The caller selects the thread and ancestry before applying entries.
    pub fn apply(&mut self, entry: &LogEntryKind) {
        match entry {
            LogEntryKind::ModelChange {
                provider, model_id, ..
            } => {
                self.model = Some((provider.clone(), model_id.clone()));
            }
            LogEntryKind::OracleModelChange { provider, model_id } => {
                self.oracle_model = Some((provider.clone(), model_id.clone()));
            }
            LogEntryKind::OracleThinkingChange { level } => {
                self.oracle_thinking = Some(level.clone());
            }
            LogEntryKind::OracleSpeedChange { speed } => {
                self.oracle_speed = Some(speed.clone());
            }
            LogEntryKind::OracleVerbosityChange { verbosity } => {
                self.oracle_verbosity = Some(verbosity.clone());
            }
            LogEntryKind::AccountChange { provider, account } => match account {
                Some(label) => {
                    self.accounts.insert(provider.clone(), label.clone());
                }
                None => {
                    self.accounts.remove(provider);
                }
            },
            LogEntryKind::ThinkingChange { level } => {
                self.thinking = Some(level.clone());
            }
            LogEntryKind::SpeedChange { speed } => {
                self.speed = Some(speed.clone());
            }
            LogEntryKind::VerbosityChange { verbosity } => {
                self.verbosity = Some(verbosity.clone());
            }
            LogEntryKind::EnvChange { .. }
            | LogEntryKind::CodeModeStore { .. }
            | LogEntryKind::GoalChange { .. }
            | LogEntryKind::SubAgentEnd { .. }
            | LogEntryKind::Context { .. } => {}
            LogEntryKind::SubAgentSpawn { settings: snap, .. } => {
                self.model = Some((snap.provider.clone(), snap.model_id.clone()));
                self.thinking = Some(snap.thinking.clone());
                self.speed = Some(snap.speed.clone());
                self.verbosity = Some(snap.verbosity.clone());
            }
            LogEntryKind::Message { message } => {
                if let Some(Message::Assistant(a)) = message.as_stored_wire() {
                    self.model = Some((a.provider.clone(), a.model.clone()));
                }
            }
            LogEntryKind::SystemPrompt { .. } => {}
            // Compaction does not change settings: it keeps the
            // retained tail's last assistant model plus any
            // pre-boundary state entries.
            LogEntryKind::Compaction { .. } | LogEntryKind::CompactionFailed { .. } => {}
        }
    }
}

/// A linearized, read-only view of (a slice of) a session log. Produced
/// by [`LogSnapshot::linearize`] and passed to the model for inference.
///
/// The view carries both the underlying [`LogEntry`] sequence
/// (for callers that need entry-level provenance, e.g. resume-time
/// repair walks and history rendering) and a pre-extracted
/// [`Message`] projection for the wire layer, which only cares
/// about messages.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThreadHistory {
    session_id: String,
    entries: Vec<LogEntry>,
}

impl ThreadHistory {
    /// Construct a read-only view from a session id and a linear list
    /// of entries. Crate-internal: external callers obtain a `ThreadHistory`
    /// from [`LogSnapshot::linearize`], never by hand.
    pub(crate) fn from_entries(session_id: String, entries: Vec<LogEntry>) -> Self {
        Self {
            session_id,
            entries,
        }
    }

    /// Get all entries in this linearized view.
    pub fn entries(&self) -> &[LogEntry] {
        &self.entries
    }

    /// Fold committed writes from the full selected thread ancestry. Compaction
    /// changes model context, not the lifetime of stored values.
    pub fn code_mode_store(&self) -> BTreeMap<String, serde_json::Value> {
        let mut store = BTreeMap::new();
        for entry in &self.entries {
            if let LogEntryKind::CodeModeStore { writes } = &entry.entry {
                store.extend(writes.clone());
            }
        }
        store
    }

    /// The last compaction of this view: the index of the first entry it
    /// kept, its summary and the earlier user messages it kept.
    fn kept(&self) -> Option<(usize, &String, &Vec<EntryId>)> {
        let entries = self.entries.iter().enumerate().rev();
        let (c, summary, first_kept, retained) =
            entries
                .into_iter()
                .find_map(|(c, entry)| match &entry.entry {
                    LogEntryKind::Compaction {
                        summary,
                        first_kept_entry_id,
                        retained_user_entry_ids,
                        ..
                    } => Some((c, summary, first_kept_entry_id, retained_user_entry_ids)),
                    _ => None,
                })?;
        // `first_kept` should be on this linearized chain; if it is
        // missing (a corrupt or hand-edited log) fall back to the
        // compaction marker's own index so we drop nothing extra.
        let first = self
            .entries
            .iter()
            .position(|entry| &entry.id == first_kept);
        let k = first.unwrap_or_else(|| {
            if self.entries.iter().any(|entry| {
                matches!(
                    entry.entry,
                    LogEntryKind::SubAgentSpawn {
                        inherit_context: true,
                        ..
                    }
                )
            }) {
                // An owned-only view omits the ancestor containing the cut.
                // All entries owned by the child follow that ancestor.
                return 0;
            }
            tracing::warn!(
                "compaction first_kept_entry_id {first_kept} missing from linearized view; \
                 projecting from the compaction marker so nothing extra is dropped"
            );
            c
        });
        Some((k, summary, retained))
    }

    /// The entries the model context is read from: those from the first
    /// one the last compaction kept, or all of them. What precedes them is
    /// summarized, and of a read that does not hold its whole session only
    /// some of it is here.
    pub fn context_entries(&self) -> &[LogEntry] {
        match self.kept() {
            Some((k, _, _)) => &self.entries[k..],
            None => &self.entries,
        }
    }

    /// Get the number of message entries only (excluding system prompt).
    pub fn message_count(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| entry.entry.is_message())
            .count()
    }

    /// Project every model-input message using `present`, in chronological
    /// order. Honors the latest compaction (see
    /// [`Self::projected_agent_messages`]): the summarized prefix is
    /// replaced by selected users and one synthetic summary message.
    /// Non-message entries (system prompt, settings) are skipped. The wire
    /// layer only cares about the messages.
    pub fn messages(&self, present: NotificationPresenter) -> Vec<Message> {
        self.projected_agent_messages()
            .iter()
            .filter_map(|m| m.to_projected_wire(present))
            .collect()
    }

    /// Borrow every [`AgentMessage`] in this view, in chronological
    /// order. The transcript-shaped projection used to seed the agent
    /// on resume. Honors the latest compaction (see
    /// [`Self::projected_agent_messages`]).
    pub fn agent_messages(&self) -> Vec<AgentMessage> {
        self.projected_agent_messages()
    }

    /// Project entries to the agent transcript, honoring the latest
    /// compaction: everything before its `first_kept_entry_id` is
    /// replaced by historical user messages and a synthetic summary message.
    ///
    /// The last compaction wins — its summary already folds in any
    /// earlier compaction and its `first_kept_entry_id` points past the
    /// earlier boundary. Its frozen user selection, summary, and retained
    /// tail reconstruct the full reduced context.
    fn projected_agent_messages(&self) -> Vec<AgentMessage> {
        let message = |entry: &LogEntry| match &entry.entry {
            LogEntryKind::Message { message } => Some(expand_message(message.clone())),
            _ => None,
        };
        match self.kept() {
            Some((k, summary, retained)) => self.compacted(k, summary, retained),
            None => self.entries.iter().filter_map(message).collect(),
        }
    }

    /// The agent transcript of a compaction that keeps the entries from
    /// index `k` on, with `summary` and the earlier user messages
    /// `retained_users` in front of them.
    fn compacted(&self, k: usize, summary: &str, retained_users: &[EntryId]) -> Vec<AgentMessage> {
        let message = |entry: &LogEntry| match &entry.entry {
            LogEntryKind::Message { message } => Some(expand_message(message.clone())),
            _ => None,
        };
        let mut out: Vec<AgentMessage> = Vec::new();
        let users = retained_user_messages(&self.entries[..k], retained_users);
        if !users.is_empty() {
            out.push(AgentMessage::wire(Message::User(
                aj_models::types::UserMessage::text(crate::compaction::RETAINED_USER_CONTEXT),
            )));
            out.extend(
                users
                    .into_iter()
                    .map(|message| expand_message(message.clone())),
            );
        }
        out.push(crate::compaction::summary_message(summary));
        out.extend(self.entries[k..].iter().filter_map(message));
        out
    }

    /// The messages the model is sent once a compaction with this
    /// summary, first kept entry and retained user messages is the
    /// branch's last. `None` when the branch does not hold `first_kept`.
    pub(crate) fn messages_after_compaction(
        &self,
        summary: &str,
        first_kept: &EntryId,
        retained_users: &[EntryId],
        present: NotificationPresenter,
    ) -> Option<Vec<Message>> {
        let k = self.entries.iter().position(|e| &e.id == first_kept)?;
        let messages = self.compacted(k, summary, retained_users);
        Some(
            messages
                .iter()
                .filter_map(|m| m.to_projected_wire(present))
                .collect(),
        )
    }

    /// Extract the session settings recorded on this path. One
    /// forward scan over [`Self::entries`], keeping the last value
    /// seen per axis. `ModelChange` entries and assistant-role
    /// messages both update the model; a `SubAgentSpawn` snapshot updates the
    /// inference axes. The complete branch environment is read separately via
    /// [`LogSnapshot::session_env`], without compaction filtering.
    pub fn settings(&self) -> SessionSettings {
        let mut settings = SessionSettings::default();
        for entry in &self.entries {
            settings.apply(&entry.entry);
        }
        settings
    }
}

// Resolve only within the supplied prefix, in original chronology. Invalid
// references in a damaged checkpoint cannot import another branch, promote a
// task notification to a user request, or duplicate a message already in the tail.
fn retained_user_messages<'a>(entries: &'a [LogEntry], ids: &[EntryId]) -> Vec<&'a AgentMessage> {
    let selected: BTreeSet<_> = ids.iter().collect();
    entries
        .iter()
        .filter_map(|entry| match &entry.entry {
            LogEntryKind::Message { message }
                if selected.contains(&entry.id)
                    && matches!(message.as_stored_wire(), Some(Message::User(_))) =>
            {
                Some(message)
            }
            _ => None,
        })
        .collect()
}

/// One surviving user thread in a whole-session snapshot. The parent
/// may survive only as shared history, absent from the directory.
#[derive(Debug, Clone)]
pub struct SnapshotBranch {
    pub id: ThreadId,
    pub tag: Option<String>,
    pub archived: bool,
    pub parent_id: Option<ThreadId>,
    pub fork_entry_id: Option<EntryId>,
    /// An empty fork ends at the entry it continues from.
    pub head_id: Option<EntryId>,
}

/// Entries of one session by position, with the threads they are filed
/// in: the value a read of the store returns, and a client's cache of
/// what it was given.
///
/// It holds what its read named and nothing keeps it in step with the
/// store afterwards. [`SessionLog::whole`] reads one that holds the
/// whole session, and [`SessionLog::branch_read`] one that holds a branch
/// from where its model context starts (see [`Window`]).
///
/// Entries are immutable and shared between clones. Cloning copies
/// metadata, not payloads.
#[derive(Debug, Clone)]
pub struct LogSnapshot {
    session_id: String,
    branches: Vec<SnapshotBranch>,
    /// The entries held, by position ([`EntryRef::seq`]), each with the
    /// thread it is filed under.
    held: BTreeMap<u64, (usize, Arc<LogEntry>)>,
    /// Position of each held entry.
    positions: HashMap<EntryId, u64>,
    /// Position of the last entry this value knows of, held or not. The
    /// entries of a draft follow the stored ones here, in the order their
    /// creation writes them.
    count: u64,
    /// The entry the branch this snapshot shows ends at: the last entry
    /// of the main agent's thread, the entry an empty thread or an empty
    /// draft continues from, or a draft's last main entry. `None` only
    /// while the session has no main-thread entry. Readers select the
    /// branch by it.
    head: Option<EntryId>,
    /// Every thread of the session the read knew of, whether its entries
    /// are held or not.
    threads: crate::threads::Threads,
    window: Window,
    /// The entry a read of a branch was planned for, with its thread and
    /// position. A read of the state at an entry does not hold the entry.
    anchor: Option<(EntryId, usize, u64)>,
}

/// What a snapshot that does not hold its whole session holds of its
/// branch, and what stands in for the rest.
///
/// Of the branch that ends at its head it holds
///
/// - every entry from `from` on
/// - every state entry before `from`: settings, goals, the environment
///   and compactions are read from them, and they are few
/// - the main agent's last response before `from`, which names the model
///   in use there
/// - in a read of the model context, the user's messages that the
///   compactions from `from` on kept. The last one's are part of it.
///
/// and the meta entries, which belong to every branch. `from` is the
/// start of the branch's model context, or of the display tail in a read
/// for a client.
///
/// A client that shows the branch starts at `from` in the state one that
/// showed the whole session would be in there. `usage` carries what the
/// completed responses of the main agent before `from` reported, held or
/// not, so a client does not count the one it meets there again.
///
/// A sub-agent run that ended before `from` is not held and not shown.
/// [`runs_in_window`] says what a client's read holds of one that
/// reaches past `from`.
///
/// A snapshot that holds everything has `from == 1` and nothing carried.
#[derive(Debug, Clone)]
struct Window {
    from: u64,
    usage: aj_models::types::Usage,
}

impl Default for Window {
    fn default() -> Self {
        Self {
            from: 1,
            usage: Default::default(),
        }
    }
}

/// What to read from the store of the branch ending at `head`.
#[derive(Clone)]
struct HistoryPlan {
    session_id: String,
    threads: crate::threads::Threads,
    /// The head's id, thread and position.
    head: (EntryId, usize, u64),
    /// The session's last position when the plan was made.
    count: u64,
}

/// How much of a branch a read returns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scope {
    /// A client's window: the display tail, with what the sub-agent runs
    /// that reach into it show there (see [`runs_in_window`]).
    Window,
    /// The main agent's model context, with the state entries of the
    /// sub-agent runs that reach into it: how each was spawned and ended.
    /// With `users`, also every message the user sent before it. A
    /// compaction chooses the ones to keep among all of them (see
    /// [`crate::compaction::prepare_compaction`]).
    Context { users: bool, runs: bool },
    /// What settings, the goal and the environment at the head are read
    /// from: the state entries and the main agent's last response.
    State,
    /// The runs of one sub-agent on the branch, whole.
    Runs { agent: usize, users: bool },
    /// The whole session: every branch and every run.
    Whole,
}

/// The initial-session entries a read returns before their first commit.
type DraftRead = Vec<Arc<LogEntry>>;

/// A pending read of a session. Its scope says of what: what an agent's
/// transcript is built from, the state at an entry, the whole session,
/// or what a client is given at an attach and as a page (see
/// [`SessionLog::branch_read`], [`SessionLog::whole`] and
/// [`SessionLog::client_read`]). Planned under the log lock, it reads
/// what the session held then, whatever is committed while it runs.
pub struct ThreadRead {
    timeline: crate::sqlite::Timeline,
    database: PathBuf,
    project_id: String,
    session_id: String,
    /// `None` for a session the store does not hold, and while a stored
    /// one has no branch to select.
    plan: Option<HistoryPlan>,
    /// Whether the store holds the session.
    stored: bool,
    /// The session's last position when the read was planned.
    count: u64,
    scope: Scope,
    /// The head of the snapshot the read returns.
    head: Option<EntryId>,
    /// The draft the main agent is on, when the read is of its branch.
    draft: Option<DraftRead>,
}

/// What [`HistoryPlan::read`] returned.
struct LoadedBranch {
    plan: HistoryPlan,
    window: Window,
    /// The entries read, each with its position and thread.
    entries: BTreeMap<u64, (usize, LogEntry)>,
    /// What the sub-agents whose runs reach into a [`Scope::Window`]
    /// reported before it.
    sub_usage: BTreeMap<usize, aj_models::types::Usage>,
}

impl ThreadRead {
    /// Keep the read to what settings, the goal and the environment at
    /// the entry are read from. The snapshot then answers
    /// [`ThreadHistory::settings`] of the branch, [`LogSnapshot::goal_at`]
    /// and [`LogSnapshot::session_env`], and holds no transcript.
    pub fn state_only(mut self) -> Self {
        self.scope = Scope::State;
        self
    }

    /// Also read every message the user sent on the branch, for a caller
    /// that plans a compaction.
    pub fn with_user_messages(mut self) -> Self {
        match &mut self.scope {
            Scope::Context { users, .. } | Scope::Runs { users, .. } => *users = true,
            _ => {}
        }
        self
    }

    /// Run the read. Blocking database I/O on a connection of its own,
    /// none at all for a session the store does not hold.
    pub fn read(self) -> Result<LogSnapshot, SessionError> {
        if !self.stored {
            return Ok(self.read_on(None)?);
        }
        let store = self.store()?;
        Ok(self.read_on(Some(&store))?)
    }

    /// A connection of this read's own.
    fn store(&self) -> Result<crate::sqlite::SqliteStore, SqliteError> {
        let mut store =
            crate::sqlite::SqliteStore::open_project_read_only(&self.database, &self.project_id)?;
        store.timeline = self.timeline.clone();
        Ok(store)
    }

    /// Run the read on `store`, which is absent for a session that is
    /// not stored.
    fn read_on(
        self,
        store: Option<&crate::sqlite::SqliteStore>,
    ) -> Result<LogSnapshot, SqliteError> {
        let mut snapshot = match (store, self.plan) {
            (Some(store), Some(plan)) if self.scope != Scope::Whole => {
                LogSnapshot::loaded(plan.read(store, self.scope)?)
            }
            // Without a branch to select there is no long thread either,
            // so that session is read whole too.
            (Some(store), plan) => {
                // Exclude later commits: the draft in this plan may now be stored.
                let mut whole = LogSnapshot::whole(store, &self.session_id, self.count)?;
                // Deleting an unrelated sibling can change the in-memory
                // indexes, never the selected thread's UUID.
                whole.anchor = plan.and_then(|plan| {
                    let (head, index, at) = plan.head;
                    let id = plan.threads.get(index)?.id?;
                    Some((head, whole.threads.thread_of(id)?, at))
                });
                whole
            }
            (None, _) => LogSnapshot::new(self.session_id),
        };
        snapshot.head = self.head;
        if let Some(entries) = &self.draft {
            snapshot.follow_with(entries);
        }
        Ok(snapshot)
    }
}

impl HistoryPlan {
    /// Read `scope` of the branch by its threads: the head's up to the
    /// head, then each one it continues from up to the fork point. Every
    /// read is a range of one thread, and nothing of a sibling branch or
    /// of a sub-agent run the read does not reach is passed over.
    fn read(
        self,
        store: &crate::sqlite::SqliteStore,
        scope: Scope,
    ) -> Result<LoadedBranch, SqliteError> {
        let session = &self.session_id;
        let threads = &self.threads;
        let head = (self.head.1, self.head.2);
        let path = threads.path(Some(head));
        let ancestry = threads.ancestry(Some(head));
        let end = self.count.saturating_add(1);
        let loaded = |plan: Self, entries, window, sub_usage| LoadedBranch {
            plan,
            window,
            entries,
            sub_usage,
        };
        if let Scope::Runs { agent: n, users } = scope {
            let mut entries = BTreeMap::new();
            let runs = threads.iter().enumerate();
            let owner = AgentId::Sub(n);
            for (index, run) in runs.filter(|(_, run)| run.owner == owner) {
                if let Some(tip) = path.tip(index, run)
                    && let Some(span) = span(threads, index, tip)
                {
                    for (seq, entry) in store.entries(span, false)? {
                        entries.insert(seq, (index, entry));
                    }
                }
            }
            let own_tail = !users
                && entries
                    .values()
                    .rev()
                    .find_map(|(_, entry)| {
                        if let LogEntryKind::Compaction {
                            first_kept_entry_id,
                            ..
                        } = &entry.entry
                        {
                            Some(
                                entries
                                    .values()
                                    .any(|(_, candidate)| candidate.id == *first_kept_entry_id),
                            )
                        } else {
                            None
                        }
                    })
                    .unwrap_or(false);
            let endpoints: Vec<_> = entries
                .values()
                .filter_map(|(_, entry)| {
                    matches!(
                        entry.entry,
                        LogEntryKind::SubAgentSpawn {
                            inherit_context: true,
                            ..
                        }
                    )
                    .then(|| entry.parent_id.clone())
                    .flatten()
                })
                .collect();
            for endpoint in endpoints.into_iter().filter(|_| !own_tail) {
                let at = store.locate(session, &endpoint)?.ok_or_else(|| {
                    SqliteError::Invalid("inherited context endpoint is missing".into())
                })?;
                let thread = threads.thread_of(at.thread).expect("parent thread is held");
                let parent = HistoryPlan {
                    session_id: session.clone(),
                    threads: threads.clone(),
                    head: (endpoint, thread, at.seq),
                    count: self.count,
                }
                .read(store, Scope::Context { users, runs: false })?;
                entries.extend(parent.entries);
            }
            // Child checkpoints can retain original ancestor users that the
            // parent's checkpoint did not retain.
            let end = threads
                .run_of(Some(head), n)
                .map(|i| (i, threads.get(i).unwrap().tip));
            let inherited_ancestry = threads.ancestry(end);
            let wanted = kept_messages(
                store,
                session,
                threads,
                &inherited_ancestry,
                entries.values().map(|(_, entry)| entry),
            )?;
            for (seq, thread, entry) in read_entries(store, session, wanted)? {
                entries.insert(seq, (thread, entry));
            }
            return Ok(loaded(self, entries, Window::default(), BTreeMap::new()));
        }
        let mut entries = branch_state(store, threads, &ancestry, self.count)?;
        if scope == Scope::State {
            // The main agent's last response names the model in use.
            let response = last_response(store, threads, &ancestry, head.1.saturating_add(1))?;
            for (seq, thread, entry) in
                read_entries(store, session, response.into_iter().collect())?
            {
                entries.insert(seq, (thread, entry));
            }
            return Ok(loaded(self, entries, Window::default(), BTreeMap::new()));
        }

        let from = if scope == Scope::Window {
            // A client's window starts at the display tail, which is all
            // it shows before it asks for a page.
            let main = AgentId::Main;
            stored_page_start(store, threads, &path, head, main, end, DISPLAY_TAIL)?
        } else {
            // The model context starts at the first entry the branch's
            // last compaction kept.
            let compaction = entries
                .values()
                .rev()
                .find_map(|(_, entry)| match &entry.entry {
                    LogEntryKind::Compaction {
                        first_kept_entry_id,
                        ..
                    } if entry.thread == ThreadKind::Main => Some(first_kept_entry_id.clone()),
                    _ => None,
                });
            let mut context_start = 1;
            if let Some(first_kept) = compaction
                && let Some(at) = store.locate(session, &first_kept)?
                && let Some(thread) = threads.thread_of(at.thread)
                && on_branch(&ancestry, thread, at.seq)
            {
                context_start = at.seq;
            }
            context_start
        };

        // The branch from there on, and the sub-agent runs that reach
        // past it.
        for (thread, upto) in &ancestry {
            if *upto < from {
                continue;
            }
            if let Some(mut span) = span(threads, *thread, *upto) {
                span.after = span.after.max(from - 1);
                for (seq, entry) in store.entries(span, false)? {
                    entries.insert(seq, (*thread, entry));
                }
            }
        }
        let mut sub_usage = BTreeMap::new();
        if scope == Scope::Window {
            sub_usage = runs_in_window(store, session, threads, &path, from..end, &mut entries)?;
        } else if !matches!(scope, Scope::Context { runs: false, .. }) {
            for (index, tip) in runs_reaching(threads, &path, from..end) {
                if let Some(span) = span(threads, index, tip) {
                    for (seq, entry) in store.entries(span, true)? {
                        entries.insert(seq, (index, entry));
                    }
                }
            }
        }

        // What stands in for the main agent's messages before the window.
        // The user's messages a compaction kept are model context, which
        // a client's window is not read for.
        let mut wanted = BTreeMap::new();
        if scope != Scope::Window {
            let window = entries.range(from..).map(|(_, (_, entry))| entry);
            wanted = kept_messages(store, session, threads, &ancestry, window)?;
        }
        wanted.extend(last_response(store, threads, &ancestry, from)?);
        if matches!(scope, Scope::Context { users: true, .. }) {
            let spans = spans_before(threads, &ancestry, from);
            store.walk(&spans, false, Some("user"), |row| {
                if let Some(thread) = threads.thread_of(row.thread) {
                    wanted.insert(row.seq, thread);
                }
                true
            })?;
        }
        wanted.retain(|seq, _| !entries.contains_key(seq));
        for (seq, thread, entry) in read_entries(store, session, wanted)? {
            entries.insert(seq, (thread, entry));
        }
        let window = Window {
            from,
            usage: usage_before(store, threads, &ancestry, from)?,
        };
        Ok(loaded(self, entries, window, sub_usage))
    }
}

impl HistoryPlan {
    /// What the goal at the branch's head has used (see [`GoalUsage`] for
    /// the rule). Zero when the branch has no goal there.
    ///
    /// Read are the branch's state entries, and of each stretch in which
    /// the goal was active: the usage index of its responses, its state
    /// entries, the row types of its entries one row at a time, and the
    /// timestamps of the entries where the agents began and ended a
    /// stretch of work. No message is read. The cost grows with the time
    /// the goal was active, which an open and a head switch pay.
    fn goal_usage(&self, store: &crate::sqlite::SqliteStore) -> Result<GoalUsage, SqliteError> {
        let threads = &self.threads;
        let head = (self.head.1, self.head.2);
        let path = threads.path(Some(head));
        let ancestry = threads.ancestry(Some(head));
        let state = branch_state(store, threads, &ancestry, self.count)?;
        let records = state
            .iter()
            .filter_map(|(seq, (_, entry))| match &entry.entry {
                LogEntryKind::GoalChange { goal } if entry.thread == ThreadKind::Main => {
                    Some((*seq, goal.as_ref()))
                }
                _ => None,
            });
        let records: Vec<_> = records.collect();
        let mut used = GoalUsage::default();
        let Some(&(_, Some(current))) = records.last() else {
            return Ok(used);
        };
        // The stretches of time worked, each as the positions of the
        // entries it lies between.
        let active = |index: usize| {
            let goal: Option<&GoalRecord> = records[index].1;
            goal.is_some_and(|goal| goal.id == current.id && goal.status == GoalStatus::Active)
        };
        let mut worked: Vec<(u64, u64)> = Vec::new();
        for (index, (record, _)) in records.iter().enumerate() {
            // A record that repeats active starts no stretch.
            if !active(index) || (index > 0 && active(index - 1)) {
                continue;
            }
            let end = (index + 1..records.len()).find(|next| !active(*next));
            let upto = end.map_or(self.count, |end| records[end].0 - 1);
            let within = |thread: usize, tip: u64| {
                let mut span = span(threads, thread, tip.min(upto))?;
                span.after = span.after.max(*record);
                (span.after < span.upto).then_some(span)
            };
            let branch = ancestry
                .iter()
                .filter_map(|(thread, tip)| within(*thread, *tip));
            let runs = runs_reaching(threads, &path, record + 1..upto + 1);
            let runs = runs
                .into_iter()
                .filter_map(|(index, tip)| within(index, tip));
            let spans: Vec<_> = branch.chain(runs).collect();
            for span in &spans {
                store.usage(*span, true, |_, reported| {
                    used.tokens = used.tokens.saturating_add(tokens_spent(&reported));
                })?;
                for (_, entry) in store.entries(*span, true)? {
                    if let LogEntryKind::Compaction { usage, .. } = &entry.entry {
                        used.tokens = used.tokens.saturating_add(tokens_spent(usage));
                    }
                }
            }
            let mut clock = WorkClock::default();
            clock.entry("goal_change", *record);
            store.walk(&spans, false, None, |row| {
                match (clock.entry(row.kind, row.seq), worked.last_mut()) {
                    (Some((from, to)), Some((_, last))) if *last == from => *last = to,
                    (Some(stretch), _) => worked.push(stretch),
                    (None, _) => {}
                }
                true
            })?;
        }
        for (from, to) in worked {
            let from = store.timestamp(&self.session_id, from)?;
            let to = store.timestamp(&self.session_id, to)?;
            if let (Some(from), Some(to)) = (from, to) {
                used.time += (to - from).to_std().unwrap_or_default();
            }
        }
        Ok(used)
    }
}

/// `entries`, each at its position, with the threads they are filed in.
fn entries_of(
    threads: &crate::threads::Threads,
    entries: Vec<(u64, usize, Arc<LogEntry>)>,
) -> Entries {
    let mut used = BTreeSet::new();
    for (_, thread, _) in &entries {
        let mut next = Some(*thread);
        while let Some(index) = next
            && used.insert(index)
        {
            let parent = threads.get(index).and_then(|thread| thread.parent);
            next = parent.map(|(parent, _)| parent);
        }
    }
    let stored = |index: usize| threads.get(index).and_then(|thread| thread.id);
    let info = |index: usize| {
        let thread = threads.get(index)?;
        let parent = match thread.parent {
            Some((parent, at)) => Some((stored(parent)?, at)),
            None => None,
        };
        Some(ThreadInfo {
            id: thread.id?,
            sub_agent: match thread.owner {
                AgentId::Sub(n) => Some(n),
                AgentId::Main => None,
            },
            parent,
        })
    };
    Entries {
        threads: used.into_iter().filter_map(info).collect(),
        entries: entries
            .into_iter()
            .filter_map(|(seq, thread, entry)| {
                let thread = stored(thread)?;
                Some(PlacedEntry { seq, thread, entry })
            })
            .collect(),
    }
}

/// What a client is given at an attach (see [`SessionLog::client_read`]).
#[derive(Clone, Debug)]
pub struct ClientBlock {
    /// Present when the block starts afresh, absent when it continues
    /// from the client's cursor.
    pub start: Option<ViewStart>,
    pub entries: Entries,
    /// Position of the session's last entry when the read was planned.
    /// Every entry of the branch up to it is in the block or below the
    /// cursor.
    pub last_seq: u64,
}

/// A reader was given an entry of a thread it was never told of.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[error("an entry names thread {0}, which the reader does not know")]
pub struct UnknownThread(pub ThreadId);

/// What a client is given of the branch a read was planned for (see
/// [`SessionLog::client_read`]).
impl ThreadRead {
    /// Position of the session's last entry when the read was planned.
    pub fn last_seq(&self) -> u64 {
        self.count
    }

    /// The entries of the branch after position `after`, or the recent
    /// tail with its start when `after` is `None`. Blocking database I/O
    /// on a connection of its own.
    pub fn block(&self, after: Option<u64>) -> Result<ClientBlock, SessionError> {
        let empty = |start| ClientBlock {
            start,
            entries: Entries::default(),
            last_seq: self.count,
        };
        let whole = ViewStart {
            from: 1,
            usage: Default::default(),
            sub_usage: BTreeMap::new(),
            shown_from: 1,
        };
        if !self.stored {
            return Ok(empty(after.is_none().then_some(whole)));
        }
        let store = self.store()?;
        let Some(plan) = &self.plan else {
            // Nothing to select a window by, so there is no long thread
            // either. The session is read whole, up to where the plan saw
            // it.
            let log = LogSnapshot::whole(&store, &self.session_id, self.count)?;
            let entries = log.range(1, self.count.saturating_add(1));
            let entries =
                entries.map(|(seq, thread, entry)| (seq, thread, Arc::new(entry.clone())));
            return Ok(ClientBlock {
                entries: entries_of(&log.threads, entries.collect()),
                ..empty(Some(whole))
            });
        };
        let (start, entries) = match after {
            Some(after) => (None, plan.read_after(&store, after)?),
            None => {
                let branch = plan.clone().read(&store, Scope::Window)?;
                let start = ViewStart {
                    from: branch.window.from,
                    usage: branch.window.usage,
                    sub_usage: branch.sub_usage,
                    shown_from: branch.window.from,
                };
                (Some(start), branch.entries)
            }
        };
        let entries = entries.into_iter();
        let entries = entries.map(|(seq, (thread, entry))| (seq, thread, Arc::new(entry)));
        Ok(ClientBlock {
            entries: entries_of(&plan.threads, entries.collect()),
            ..empty(start)
        })
    }

    /// `agent`'s page of history before position `before`, starting at
    /// one of its messages at least `limit` entries back. Blocking
    /// database I/O on a connection of its own.
    pub fn page(&self, agent: AgentId, before: u64, limit: u64) -> Result<Page, SessionError> {
        let before = before.clamp(1, self.count.saturating_add(1));
        let Some(plan) = self.plan.as_ref().filter(|_| self.stored) else {
            return Ok(Page {
                agent,
                start: 1,
                end: before,
                usage: None,
                sub_usage: BTreeMap::new(),
                entries: Entries::default(),
            });
        };
        Ok(plan.read_page(&self.store()?, agent, before, limit)?)
    }
}

impl HistoryPlan {
    /// The entries a view of the branch shows after position `after`:
    /// those of its threads, of the sub-agent runs on it and the meta
    /// entries.
    fn read_after(
        &self,
        store: &crate::sqlite::SqliteStore,
        after: u64,
    ) -> Result<BTreeMap<u64, (usize, LogEntry)>, SqliteError> {
        let threads = &self.threads;
        let head = (self.head.1, self.head.2);
        let path = threads.path(Some(head));
        let ancestry = threads.ancestry(Some(head));
        let mut entries = BTreeMap::new();
        for (thread, upto) in &ancestry {
            let Some(mut span) = span(threads, *thread, *upto) else {
                continue;
            };
            span.after = span.after.max(after);
            for (seq, entry) in store.entries(span, false)? {
                entries.insert(seq, (*thread, entry));
            }
            // The meta entries are filed beside the root thread and
            // belong to the branch wherever it leaves that thread.
            if threads.get(*thread).is_some_and(|t| t.parent.is_none()) {
                span.after = span.after.max(*upto);
                span.upto = self.count;
                for (seq, entry) in store.entries(span, true)? {
                    if entry.thread == ThreadKind::Meta {
                        entries.insert(seq, (*thread, entry));
                    }
                }
            }
        }
        let end = self.count.saturating_add(1);
        for (index, tip) in runs_reaching(threads, &path, after.saturating_add(1)..end) {
            if let Some(mut span) = span(threads, index, tip) {
                span.after = span.after.max(after);
                for (seq, entry) in store.entries(span, false)? {
                    entries.insert(seq, (index, entry));
                }
            }
        }
        Ok(entries)
    }

    /// `agent`'s page of history before `before` (see [`ThreadRead::page`]).
    /// The main agent's page comes with what a window that starts at it
    /// needs (see [`Window`]) and what the sub-agent runs that reach into
    /// it show there (see [`runs_in_window`]). A sub-agent's page comes
    /// with its runs on the branch, whole.
    fn read_page(
        &self,
        store: &crate::sqlite::SqliteStore,
        agent: AgentId,
        before: u64,
        limit: u64,
    ) -> Result<Page, SqliteError> {
        let threads = &self.threads;
        let session = &self.session_id;
        let head = (self.head.1, self.head.2);
        let path = threads.path(Some(head));
        let owner = agent;
        let start = stored_page_start(store, threads, &path, head, owner, before, limit)?;
        let mut entries = BTreeMap::new();
        let mut usage = None;
        let mut sub_usage = BTreeMap::new();
        let runs = match owner {
            AgentId::Main => {
                let ancestry = threads.ancestry(Some(head));
                for (thread, upto) in &ancestry {
                    let last = (*upto).min(before.saturating_sub(1));
                    let Some(mut span) = span(threads, *thread, last) else {
                        continue;
                    };
                    span.after = span.after.max(start - 1);
                    for (seq, entry) in store.entries(span, false)? {
                        entries.insert(seq, (*thread, entry));
                    }
                }
                let wanted = last_response(store, threads, &ancestry, start)?;
                for (seq, thread, entry) in
                    read_entries(store, session, wanted.into_iter().collect())?
                {
                    entries.insert(seq, (thread, entry));
                }
                usage = Some(usage_before(store, threads, &ancestry, start)?);
                let range = start..before;
                sub_usage = runs_in_window(store, session, threads, &path, range, &mut entries)?;
                Vec::new()
            }
            // The agent's runs on the branch.
            _ => {
                let runs = threads.iter().enumerate();
                runs.filter(|(_, run)| run.owner == owner)
                    .filter_map(|(index, run)| Some((index, path.tip(index, run)?)))
                    .collect()
            }
        };
        for (index, tip) in runs {
            if let Some(span) = span(threads, index, tip) {
                for (seq, entry) in store.entries(span, false)? {
                    entries.insert(seq, (index, entry));
                }
            }
        }
        let entries = entries.into_iter();
        let entries = entries.map(|(seq, (thread, entry))| (seq, thread, Arc::new(entry)));
        Ok(Page {
            agent,
            start,
            end: before,
            usage,
            sub_usage,
            entries: entries_of(threads, entries.collect()),
        })
    }
}

/// The state entries of the branch whose threads are `ancestry`, each with
/// its position and thread: settings, goals, the environment and
/// compactions are read from them. `count` is the session's last position.
///
/// The meta entries are among them. They are filed beside the root
/// thread's messages and belong to every branch, wherever it leaves
/// the root.
fn branch_state(
    store: &crate::sqlite::SqliteStore,
    threads: &crate::threads::Threads,
    ancestry: &[(usize, u64)],
    count: u64,
) -> Result<BTreeMap<u64, (usize, LogEntry)>, SqliteError> {
    let mut entries = BTreeMap::new();
    for (thread, upto) in ancestry {
        let Some(mut span) = span(threads, *thread, *upto) else {
            continue;
        };
        let root = threads.get(*thread).is_some_and(|t| t.parent.is_none());
        if root {
            span.upto = count;
        }
        for (seq, entry) in store.entries(span, true)? {
            if seq <= *upto || entry.thread == ThreadKind::Meta {
                entries.insert(seq, (*thread, entry));
            }
        }
    }
    Ok(entries)
}

/// Whether the entry of `thread` at `seq` is on the branch whose threads
/// are `ancestry`.
fn on_branch(ancestry: &[(usize, u64)], thread: usize, seq: u64) -> bool {
    let mut ancestry = ancestry.iter();
    ancestry.any(|(on, upto)| *on == thread && seq <= *upto)
}

/// Where the user's messages sit that the compactions among `entries`
/// kept, on the branch whose threads are `ancestry`: position and
/// thread. A compaction names them by id, and they may lie far before it.
/// The last compaction's are part of the model context.
fn kept_messages<'a>(
    store: &crate::sqlite::SqliteStore,
    session: &str,
    threads: &crate::threads::Threads,
    ancestry: &[(usize, u64)],
    entries: impl Iterator<Item = &'a LogEntry>,
) -> Result<BTreeMap<u64, usize>, SqliteError> {
    let mut kept = BTreeMap::new();
    for entry in entries {
        let LogEntryKind::Compaction {
            retained_user_entry_ids,
            ..
        } = &entry.entry
        else {
            continue;
        };
        for id in retained_user_entry_ids {
            if let Some(at) = store.locate(session, id)?
                && let Some(thread) = threads.thread_of(at.thread)
                && on_branch(ancestry, thread, at.seq)
            {
                kept.insert(at.seq, thread);
            }
        }
    }
    Ok(kept)
}

/// The messages of `thread` up to `upto`, as a stretch of its stored
/// thread. `None` for the thread a view shows a draft in, which the
/// store does not have.
fn span(
    threads: &crate::threads::Threads,
    thread: usize,
    upto: u64,
) -> Option<crate::sqlite::Span> {
    let thread = threads.get(thread)?;
    Some(crate::sqlite::Span {
        thread: thread.id?,
        after: thread.parent.map_or(0, |(_, at)| at),
        upto,
    })
}

/// The sub-agent runs on `path` that started before `range` ends and
/// reach into it.
fn runs_reaching(
    threads: &crate::threads::Threads,
    path: &crate::threads::Path,
    range: std::ops::Range<u64>,
) -> Vec<(usize, u64)> {
    threads
        .iter()
        .enumerate()
        .filter_map(|(index, run)| {
            let AgentId::Sub(_) = run.owner else {
                return None;
            };
            let tip = path.tip(index, run)?;
            (run.first? < range.end && tip >= range.start).then_some((index, tip))
        })
        .collect()
}

/// What a window over `range` holds of the sub-agent runs on `path` that
/// reach into it, put into `entries`. Returns what the completed
/// responses of each such sub-agent reported before the window.
///
/// Of a run that started before the window it holds
///
/// - the run's first entry, which says how it was spawned
/// - its state entries before the window: its settings, and its end
/// - its entries from its last response before the window on, up to the
///   window's end. A response's calls are answered before the next
///   response, so no call from before that response is open there, and
///   the response is the run's report while it has no later one. A run
///   without a response before the window comes from its first entry.
///
/// A reader that walks these starts the run's part of the window in the
/// state a reader of the whole run is in there: its box, its settings,
/// its open calls and its report. The usage returned stands in for the
/// responses it does not meet.
fn runs_in_window(
    store: &crate::sqlite::SqliteStore,
    session: &str,
    threads: &crate::threads::Threads,
    path: &crate::threads::Path,
    range: std::ops::Range<u64>,
    entries: &mut BTreeMap<u64, (usize, LogEntry)>,
) -> Result<BTreeMap<usize, aj_models::types::Usage>, SqliteError> {
    let mut reported = BTreeMap::new();
    for (index, tip) in runs_reaching(threads, path, range.clone()) {
        let run = threads.get(index).expect("a thread of the plan");
        let (AgentId::Sub(n), Some(whole)) = (run.owner, span(threads, index, tip)) else {
            continue;
        };
        let own = [(index, tip)];
        let mut part = whole;
        part.upto = part.upto.min(range.end - 1);
        if let Some((response, _)) = last_response(store, threads, &own, range.start)? {
            let mut before = whole;
            before.upto = response;
            let mut first = BTreeMap::new();
            store.walk(&[before], false, None, |row| {
                first.insert(row.seq, index);
                false
            })?;
            for (seq, _, entry) in read_entries(store, session, first)? {
                entries.insert(seq, (index, entry));
            }
            for (seq, entry) in store.entries(before, true)? {
                entries.insert(seq, (index, entry));
            }
            part.after = response - 1;
        }
        for (seq, entry) in store.entries(part, false)? {
            entries.insert(seq, (index, entry));
        }
        reported.insert(n, usage_before(store, threads, &own, range.start)?);
    }
    Ok(reported)
}

/// Where `owner`'s page of history ending before `before` starts on the
/// branch ending at `head`, whose path is `path` (see
/// [`crate::threads::PageStart`]). `1` when nothing earlier can start it.
///
/// The rows the page counts are walked against append order, each
/// thread through its own index, until the page's start is found.
/// Reads no entry.
fn stored_page_start(
    store: &crate::sqlite::SqliteStore,
    threads: &crate::threads::Threads,
    path: &crate::threads::Path,
    head: (usize, u64),
    owner: AgentId,
    before: u64,
    limit: u64,
) -> Result<u64, SqliteError> {
    use crate::threads::PageStart;
    let last = before.saturating_sub(1);
    let mut spans = Vec::new();
    if owner == AgentId::Main {
        for (thread, upto) in threads.ancestry(Some(head)) {
            spans.extend(span(threads, thread, upto.min(last)));
        }
    }
    for (index, thread) in threads.iter().enumerate() {
        let counted = match owner {
            AgentId::Main => matches!(thread.owner, AgentId::Sub(_)),
            sub => thread.owner == sub,
        };
        if counted && let Some(tip) = path.tip(index, thread) {
            spans.extend(span(threads, index, tip.min(last)));
        }
    }
    // The session's first entry starts no page.
    for span in &mut spans {
        span.after = span.after.max(1);
    }
    let mut page = PageStart::new(threads, path, owner, limit);
    let mut start = 1;
    store.walk(&spans, true, None, |row| {
        let Some(thread) = threads.thread_of(row.thread) else {
            return true;
        };
        let starts = page.visit(row.seq, thread, row.class());
        if starts {
            start = row.seq;
        }
        !starts
    })?;
    Ok(start)
}

/// The stretches of the main agent's threads before `from` on the
/// branch whose threads are `ancestry`, root first, which is append order.
fn spans_before(
    threads: &crate::threads::Threads,
    ancestry: &[(usize, u64)],
    from: u64,
) -> Vec<crate::sqlite::Span> {
    let last = from.saturating_sub(1);
    let earlier = ancestry.iter().rev();
    earlier
        .filter_map(|(thread, upto)| span(threads, *thread, (*upto).min(last)))
        .collect()
}

/// Where the main agent's last response before `from` sits on the branch
/// whose threads are `ancestry`: its position and thread. It names
/// the model in use there, which the recorded settings follow.
fn last_response(
    store: &crate::sqlite::SqliteStore,
    threads: &crate::threads::Threads,
    ancestry: &[(usize, u64)],
    from: u64,
) -> Result<Option<(u64, usize)>, SqliteError> {
    let mut found = None;
    let spans = spans_before(threads, ancestry, from);
    store.walk(&spans, true, Some("assistant"), |row| {
        found = threads
            .thread_of(row.thread)
            .map(|thread| (row.seq, thread));
        false
    })?;
    Ok(found)
}

/// What the main agent's completed responses before `from` reported, on
/// the branch whose threads are `ancestry` (see [`Window`]).
fn usage_before(
    store: &crate::sqlite::SqliteStore,
    threads: &crate::threads::Threads,
    ancestry: &[(usize, u64)],
    from: u64,
) -> Result<aj_models::types::Usage, SqliteError> {
    let mut usage = aj_models::types::Usage::default();
    for span in spans_before(threads, ancestry, from) {
        store.usage(span, false, |_, reported| usage.accumulate(&reported))?;
    }
    Ok(usage)
}

/// Read the entries at `wanted`, each with its position and thread.
fn read_entries(
    store: &crate::sqlite::SqliteStore,
    session: &str,
    wanted: BTreeMap<u64, usize>,
) -> Result<Vec<(u64, usize, LogEntry)>, SqliteError> {
    let positions: Vec<u64> = wanted.keys().copied().collect();
    let found = store.entries_at(session, &positions)?;
    if found.len() != positions.len() {
        return Err(SqliteError::Invalid(format!(
            "session {session:?} changed while it was read"
        )));
    }
    let entries = wanted.into_iter().zip(found);
    Ok(entries
        .map(|((seq, thread), entry)| (seq, thread, entry))
        .collect())
}

/// A sub-agent whose thread holds something an earlier process left
/// (see [`SessionLog::sub_agents_with_work`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LeftSubAgent {
    pub agent_id: usize,
    /// Whether its turn is stored as working: the process that ran it
    /// ended before the turn did.
    pub working: bool,
}

/// Where [`SessionLog::find`] found an entry.
pub struct Found {
    /// The entry before it in its thread, as the entry was stored with.
    /// A host moves the head here to branch before the entry.
    pub parent_id: Option<EntryId>,
    /// Whether this entry can anchor a fork (see [`SessionLog::fork_branch`]).
    can_be_head: bool,
    /// Whether it is a meta entry.
    meta: bool,
    /// Whether it is a message of a user.
    user_message: bool,
    /// Its thread and position. `None` for an entry of a draft, which
    /// has neither.
    at: Option<(usize, u64)>,
}

/// A session's one write connection. Every write of the session goes
/// through it under its lock, for the length of the write: an entry, and
/// what is written beside entries (pending work in [`crate::pending`],
/// task records in [`crate::tasks`], the turn state in [`crate::turn`]).
/// So the lock is held across database I/O, and nothing that must answer
/// at once takes it (see [`Held`]).
///
/// The [`SessionLog`] holds it, and so does the session's
/// [`crate::Journal`], for the writes that cannot wait for the log lock.
pub(crate) struct StoreHandle {
    pub session_id: String,
    /// `None` until the session is stored or resumed.
    pub store: Option<crate::sqlite::SqliteStore>,
    /// Whether the database holds the session. It does from the session's
    /// first commit on.
    pub stored: bool,
    /// One gate for every write, including failure and owner shutdown.
    /// Changed under the connection lock, so stopping returns with no write
    /// in progress. A failure retains its original cause even after close.
    write_state: WriteState,
    failure_signals: Vec<PersistenceFailureSender>,
    /// What the host holds of the threads it runs.
    held: SharedHeld,
}

impl StoreHandle {
    /// The store, for a write of the stored session. A session that is
    /// not stored is refused, and so is every write once the writer is
    /// closed.
    pub(crate) fn writable(&self) -> Result<&crate::sqlite::SqliteStore, SessionError> {
        self.ensure_writable()?;
        let store = self.store.as_ref().filter(|_| self.stored);
        store.ok_or_else(|| SqliteError::SessionNotFound(self.session_id.clone()).into())
    }

    pub(crate) fn ensure_writable(&self) -> Result<(), SessionError> {
        match &self.write_state {
            WriteState::Writable => Ok(()),
            WriteState::Closed => Err(SessionError::Closed),
            WriteState::WriteFailed(failure) => Err(SessionError::WriteFailed(failure.clone())),
        }
    }

    pub(crate) fn write_failure(&self) -> Option<PersistenceFailure> {
        match &self.write_state {
            WriteState::WriteFailed(failure) => Some(failure.clone()),
            _ => None,
        }
    }

    pub(crate) fn close(&mut self) {
        if matches!(self.write_state, WriteState::Writable) {
            self.write_state = WriteState::Closed;
        }
    }

    pub(crate) fn is_closed(&self) -> bool {
        !matches!(self.write_state, WriteState::Writable)
    }

    pub(crate) fn fail(&mut self, error: impl std::fmt::Display) -> SessionError {
        if let Err(stopped) = self.ensure_writable() {
            return stopped;
        }
        let failure = PersistenceFailure::new(std::io::Error::other(error.to_string()));
        self.write_state = WriteState::WriteFailed(failure.clone());
        for signal in self.failure_signals.drain(..) {
            let _ = signal.send(failure.clone());
        }
        SessionError::WriteFailed(failure)
    }

    /// What the host holds of its threads, to read or to change after a
    /// commit. The guard is dropped before the next call to the store.
    pub(crate) fn held(&self) -> std::sync::MutexGuard<'_, Held> {
        self.held.lock().expect("held state mutex poisoned")
    }

    /// The held state, for a reader that must not wait for this
    /// connection.
    pub(crate) fn share_held(&self) -> SharedHeld {
        Arc::clone(&self.held)
    }
}

/// What a host holds in memory of the threads it runs: where its agents
/// are, whether their turns are open and what waits for them. It is what
/// the store holds, as this host's connection read and wrote it.
///
/// It has a lock of its own, which is held for the length of a memory
/// access and never across a call to the store. So reading it never waits
/// for the database. It changes only under the connection's lock (see
/// [`StoreHandle`]), after the commit the change reflects.
#[derive(Default)]
pub(crate) struct Held {
    /// Runtime state indexed by its actual owner, independent of navigation.
    pub turns: HashMap<ThreadId, crate::TurnState>,
    pub owned_runs: HashMap<ThreadId, HashMap<usize, ThreadId>>,
    /// Selection for unhosted setup and legacy log access. Runtime journals
    /// resolve owners by their immutable binding, never through this field.
    /// `None` while the setup log is preparing a draft.
    pub main: Option<ThreadId>,
    /// What waits for this host's agents, by the thread it waits on: the
    /// session's pending rows, as an open read them and as this
    /// connection wrote them since (see [`crate::pending`]). Only
    /// [`Self::hold`] and [`Self::let_go`] change it, each after the
    /// commit it reflects.
    waiting: HashMap<ThreadId, aj_agent::queue::WaitingList>,
}

pub(crate) type SharedHeld = Arc<std::sync::Mutex<Held>>;

impl Held {
    /// The stored thread of `agent` on the selected branch: the one
    /// the main agent is on, a sub-agent's run. `None` for the main agent
    /// on a draft and for a sub-agent the branch shows no run of.
    pub(crate) fn thread(&self, agent: AgentId) -> Option<ThreadId> {
        match agent {
            AgentId::Main => self.main,
            AgentId::Sub(n) => self
                .main
                .and_then(|main| self.owned_runs.get(&main))
                .and_then(|runs| runs.get(&n))
                .copied(),
        }
    }

    /// What waits for `agent` on its thread of the selected branch.
    pub(crate) fn waiting(&self, agent: AgentId) -> aj_agent::queue::WaitingList {
        let thread = self.thread(agent);
        let held = thread.and_then(|thread| self.waiting.get(&thread));
        held.cloned().unwrap_or_default()
    }

    /// Hold `item` as waiting on `thread`, where a commit saved its row.
    pub(crate) fn hold(&mut self, thread: ThreadId, item: aj_agent::queue::Waiting) {
        self.waiting.entry(thread).or_default().put(item);
    }

    /// Stop holding the item with this id, whose row a commit removed.
    pub(crate) fn let_go(&mut self, thread: ThreadId, id: &str) {
        if let Some(list) = self.waiting.get_mut(&thread) {
            list.remove(id);
            if list.is_empty() {
                self.waiting.remove(&thread);
            }
        }
    }

    /// `agent` with its thread, as the store is told whose work a row is.
    /// Work is accepted for an agent that has a thread, so one without is
    /// a broken invariant and not a state to wait out.
    pub(crate) fn owner(&self, agent: AgentId) -> Result<(AgentId, ThreadId), SqliteError> {
        let thread_id = self.thread(agent).ok_or_else(|| {
            SqliteError::NoThread(match agent {
                AgentId::Main => "the main agent".to_owned(),
                AgentId::Sub(n) => format!("sub-agent {n}"),
            })
        })?;
        Ok((agent, thread_id))
    }
}

/// A session the store does not have yet (see the [module docs](self)):
/// what its creation writes, and nothing else. Its
/// entries have no position.
#[derive(Default)]
struct Draft {
    /// Runtime handles bind to this exact draft. Its first committed action
    /// publishes the thread ID once, even when setup writes through the log.
    binding: Arc<std::sync::OnceLock<ThreadId>>,
    /// The entries the creation writes to the new thread, in order.
    entries: Vec<Arc<LogEntry>>,
    /// The label and archive marker of a session that is not stored.
    /// Those of a stored session live in the store.
    annotations: crate::sqlite::SessionAnnotations,
}

/// Where a write puts its entry.
enum Target {
    /// At the end of a stored thread.
    Thread(usize),
    /// In the thread the draft's creation makes.
    Draft,
    /// In a sub-agent's run that the write starts at a stored entry,
    /// given by thread and position and by id.
    Run {
        agent: usize,
        at: (usize, u64),
        at_id: EntryId,
    },
}

pub(crate) type SharedStore = Arc<std::sync::Mutex<StoreHandle>>;

/// How many trailing entries a freshly opened session shows before any
/// earlier history is asked for.
pub const DISPLAY_TAIL: u64 = 400;

/// The writer of one hosted session (see the [module docs](self)).
///
/// An entry is committed before anything here changes, and the thread's
/// end moves to the position the store answers. The caller holds the
/// session lock, which is what keeps a second writer out.
///
/// A write the database was too busy to take changed nothing and can be
/// made again (see [`SessionError::is_busy`]). A returned
/// [`SessionError::WriteFailed`] stops the shared writer: no later write or
/// metadata mutation can proceed. Recovery belongs to a
/// newly opened object under the session lock.
pub struct SessionLog {
    pub(crate) timeline: crate::sqlite::Timeline,
    session_id: String,
    /// The session's stored threads: fork points and last entries. An
    /// append moves a thread's end after its commit.
    threads: crate::threads::Threads,
    /// Position of the last entry the store holds.
    count: u64,
    /// The selected thread's last main entry, including initial draft settings.
    /// A resume derives it from stored state. Other branches carry their
    /// identity in [`ThreadAccess`], never by changing this head.
    head: Option<EntryId>,
    /// The session's first stored entry.
    first: Option<First>,
    /// The shared session database.
    path: PathBuf,
    working_directory: PathBuf,
    foreign: bool,
    project_id: String,
    /// The session's write connection.
    store: SharedStore,
    /// What the host holds of its threads, which the connection changes
    /// (see [`Held`]). Read here without the connection's lock.
    held: SharedHeld,
    /// Where the main agent is when it is not at the end of the stored
    /// thread [`Held::main`]: on this draft. `Some` exactly while
    /// that is `None`.
    draft: Option<Draft>,
    #[cfg(any(test, feature = "test-support"))]
    sqlite_commit_fault: bool,
    /// How long a write waits for another connection's lock (see
    /// [`Self::set_busy_wait`]).
    busy_wait: std::time::Duration,
    /// What was committed and not taken yet (see
    /// [`Self::take_committed`]): position, thread and entry.
    committed: Vec<(u64, usize, Arc<LogEntry>)>,
    /// The stored session update timestamp after the last unpublished write.
    committed_at: Option<DateTime<Utc>>,
}

/// What the log keeps of a session's first entry, which starts its first
/// thread whatever its kind.
#[derive(Clone, Debug)]
struct First {
    id: EntryId,
    /// Whether it is the system prompt.
    system_prompt: bool,
    /// Whether it is an entry of the main agent, as in a session from
    /// before system prompts were stored.
    main: bool,
}

impl First {
    fn of(entry: &LogEntry) -> Self {
        Self {
            id: entry.id.clone(),
            system_prompt: matches!(entry.entry, LogEntryKind::SystemPrompt { .. }),
            main: entry.thread == ThreadKind::Main,
        }
    }
}

impl LogSnapshot {
    fn new(session_id: String) -> Self {
        Self {
            session_id,
            branches: Vec::new(),
            held: BTreeMap::new(),
            positions: HashMap::new(),
            count: 0,
            head: None,
            threads: crate::threads::Threads::default(),
            window: Window::default(),
            anchor: None,
        }
    }

    /// The whole stored session, read at one snapshot of the store. No head
    /// is selected.
    fn whole(
        store: &crate::sqlite::SqliteStore,
        session_id: &str,
        count: u64,
    ) -> Result<Self, SqliteError> {
        let (mut threads, entries) = store.whole(session_id)?;
        let mut core = Self::new(session_id.to_owned());
        let mut annotations = threads
            .iter_mut()
            .map(|row| (row.tag.take(), row.archived))
            .collect::<Vec<_>>();
        core.threads = crate::threads::Threads::stored(threads, &store.timeline)?;
        // A writer may have advanced the tips since the read was planned.
        // Derive the ends from the entries this snapshot actually holds.
        let mut tips = vec![None; annotations.len()];
        for (seq, thread_id, entry) in entries {
            if seq > count {
                break;
            }
            let thread = core.thread_of(thread_id)?;
            if crate::threads::ends_thread(entry.thread, seq) {
                tips[thread] = Some(seq);
            }
            core.hold(seq, thread, entry);
            core.count = seq;
        }
        let entry_id = |seq| core.held.get(&seq).map(|(_, entry)| entry.id.clone());
        for (index, thread) in core.threads.iter().enumerate() {
            if !thread.is_branch() {
                continue;
            }
            let (parent_id, fork_entry_id) = match thread.parent {
                Some((parent, at)) => {
                    let Some(fork) = entry_id(at) else { continue };
                    (core.threads.get(parent).and_then(|row| row.id), Some(fork))
                }
                None => (None, None),
            };
            let (tag, archived) = &mut annotations[index];
            core.branches.push(SnapshotBranch {
                id: thread.id.expect("stored thread"),
                tag: tag.take(),
                archived: *archived,
                parent_id,
                head_id: tips[index]
                    .and_then(entry_id)
                    .or_else(|| fork_entry_id.clone()),
                fork_entry_id,
            });
        }
        Ok(core)
    }

    /// The stored Main threads in creation order, including archived
    /// and empty threads. Only populated by whole-session reads.
    pub fn branches(&self) -> &[SnapshotBranch] {
        &self.branches
    }

    /// What a read of a branch returned, as a snapshot whose head is the
    /// branch's.
    fn loaded(branch: LoadedBranch) -> Self {
        let mut snapshot = Self::new(branch.plan.session_id);
        snapshot.threads = branch.plan.threads;
        snapshot.count = branch.plan.count;
        for (seq, (thread, entry)) in branch.entries {
            snapshot.hold(seq, thread, entry);
        }
        snapshot.window = branch.window;
        snapshot.head = Some(branch.plan.head.0.clone());
        snapshot.anchor = Some(branch.plan.head);
        snapshot
    }

    /// The place of a stored thread of this session.
    fn thread_of(&self, thread_id: ThreadId) -> Result<usize, SqliteError> {
        self.threads.thread_of(thread_id).ok_or_else(|| {
            SqliteError::Invalid(format!(
                "session {:?} changed while it was read",
                self.session_id
            ))
        })
    }

    /// Hold `entry`, which the store committed at position `seq` of
    /// `thread`.
    fn land(&mut self, thread: usize, entry: Arc<LogEntry>, seq: u64) {
        self.threads.land(thread, &entry, seq);
        if entry.thread == ThreadKind::Main {
            self.head = Some(entry.id.clone());
        }
        self.count = seq;
        self.positions.insert(entry.id.clone(), seq);
        self.held.insert(seq, (thread, entry));
    }

    /// Put a draft's `entries` after this snapshot's own, as a read of
    /// the branch the main agent is on returns them. They are filed in
    /// the initial thread, in the order session creation writes them.
    /// Positions here order this value, not entries in the store.
    fn follow_with(&mut self, entries: &[Arc<LogEntry>]) {
        if entries.is_empty() {
            return;
        }
        let owner = AgentId::Main;
        let thread = self.threads.start(owner, None, None, String::new());
        for entry in entries {
            self.land(thread, Arc::clone(entry), self.count + 1);
        }
    }

    /// A reader's cache of the branch it is given, holding nothing yet.
    /// A client keeps what a host sends it in one. What stands in for
    /// the entries it is not given is the reader's to keep (see
    /// [`ViewStart`]): this value has no window.
    pub fn for_reader(session_id: String) -> Self {
        Self::new(session_id)
    }

    /// Take in entries a reader was given. An entry after every one taken
    /// in so far continues its thread, as a commit does. With `earlier`
    /// only entries before those are taken, for a page of history, whose
    /// later entries the reader is given as they were committed. An entry
    /// already held is left as it is. A sub-agent's run that a page
    /// brings ends where the last entry given of it is.
    pub fn absorb(&mut self, given: Entries, earlier: bool) -> Result<(), UnknownThread> {
        for info in given.threads {
            if self.threads.thread_of(info.id).is_some() {
                continue;
            }
            let parent = match info.parent {
                Some((thread, at)) => {
                    let thread = self.threads.thread_of(thread);
                    Some((thread.ok_or(UnknownThread(info.id))?, at))
                }
                None => None,
            };
            let owner = info.sub_agent.map_or(AgentId::Main, AgentId::Sub);
            self.threads
                .start(owner, Some(info.id), parent, EntryId::new());
        }
        for placed in given.entries {
            let thread = self.threads.thread_of(placed.thread);
            let thread = thread.ok_or(UnknownThread(placed.thread))?;
            if placed.seq > self.count {
                if !earlier {
                    self.land(thread, placed.entry, placed.seq);
                }
            } else if !self.held.contains_key(&placed.seq) {
                // A run the reader knew reaches where it was told. One a
                // page brings has no entry after the page, so it reaches
                // as far as the last entry given of it.
                let run = self.threads.get(thread);
                if run.is_some_and(|run| run.owner != AgentId::Main && run.tip < placed.seq) {
                    self.threads.land(thread, &placed.entry, placed.seq);
                }
                self.positions.insert(placed.entry.id.clone(), placed.seq);
                self.held.insert(placed.seq, (thread, placed.entry));
            }
        }
        Ok(())
    }

    /// Let go of every message held. A reader that has shown what it
    /// was given reads no message again, and what it shows is its copy.
    /// The state entries stay: a page of earlier history is read from
    /// the ones before it. A message a page gives again is held again.
    pub fn release_messages(&mut self) {
        let Self {
            held, positions, ..
        } = self;
        held.retain(|_, (_, entry)| {
            let state = !entry.entry.is_message();
            if !state {
                positions.remove(&entry.id);
            }
            state
        });
    }

    /// Hold a stored entry.
    fn hold(&mut self, seq: u64, thread: usize, entry: LogEntry) {
        self.positions.insert(entry.id.clone(), seq);
        self.held.insert(seq, (thread, Arc::new(entry)));
    }

    /// The thread and position of `id`, for a held entry, the last
    /// entry of any thread, or the entry a read was planned for.
    fn where_is(&self, id: &EntryId) -> Option<(usize, u64)> {
        if let Some(seq) = self.positions.get(id) {
            return Some((self.held.get(seq)?.0, *seq));
        }
        let anchor = self.anchor.as_ref().filter(|(anchor, _, _)| anchor == id);
        let anchor = anchor.map(|(_, thread, seq)| (*thread, *seq));
        anchor.or_else(|| self.threads.tip(id))
    }

    /// The entries a view of the branch ending at `head` shows (see
    /// [`crate::threads::Threads::path`]).
    pub(crate) fn path(&self, head: Option<&EntryId>) -> crate::threads::Path {
        // An empty fork names the parent's entry as its head. Preserve
        // which user thread selected that entry so its runs stay frozen.
        self.threads.path(head.and_then(|id| self.selection(id)))
    }

    fn selection(&self, id: &EntryId) -> Option<(usize, u64)> {
        self.anchor
            .as_ref()
            .filter(|(head, _, _)| head == id)
            .map(|(_, i, seq)| (*i, *seq))
            .or_else(|| self.where_is(id))
    }

    /// The held entries with their position and thread, in append
    /// order, from position `from` up to but not including `before`.
    pub(crate) fn range(
        &self,
        from: u64,
        before: u64,
    ) -> impl DoubleEndedIterator<Item = (u64, usize, &LogEntry)> {
        let range = (from < before).then(|| self.held.range(from..before));
        let entries = range.into_iter().flatten();
        entries.map(|(seq, (thread, entry))| (*seq, *thread, entry.as_ref()))
    }

    pub(crate) fn execution_position(&self, id: &str) -> Option<(u64, Option<ThreadId>)> {
        let seq = *self.positions.get(id)?;
        Some((seq, self.execution_owner(self.held.get(&seq)?.0)))
    }

    /// The user thread that owns the work at this position. A sub-agent
    /// belongs to the user thread it spawned from, even in a fork's view.
    fn execution_owner(&self, index: usize) -> Option<ThreadId> {
        let mut thread = self.threads.get(index)?;
        while thread.owner != AgentId::Main {
            thread = self.threads.get(thread.parent?.0)?;
        }
        thread.id
    }

    /// The held entries a view of the selected branch shows, with their
    /// position, in append order, from position `from` up to but not
    /// including `before`: the entries on the branch's path (see
    /// [`crate::threads::Threads::path`]) and every meta entry. A
    /// snapshot without a head shows all it holds.
    pub fn shown(&self, from: u64, before: u64) -> impl Iterator<Item = (u64, &LogEntry)> {
        self.shown_with_owner(from, before)
            .map(|(seq, _, entry)| (seq, entry))
    }

    /// As [`Self::shown`], also identifying the user thread that owns the
    /// work. An uncommitted draft has no stored identity yet.
    pub fn shown_with_owner(
        &self,
        from: u64,
        before: u64,
    ) -> impl Iterator<Item = (u64, Option<ThreadId>, &LogEntry)> {
        let path = self.head.as_ref().map(|head| self.path(Some(head)));
        let entries = self
            .range(from, before)
            .filter(move |(seq, thread, entry)| {
                let on_path = path.as_ref().is_none_or(|path| path.holds(*thread, *seq));
                entry.thread == ThreadKind::Meta || on_path
            });
        entries.map(|(seq, thread, entry)| (seq, self.execution_owner(thread), entry))
    }

    /// The held entries of the branch ending at `head`, last to first:
    /// those of its thread up to it, then of each thread it continues from
    /// up to the fork point. Sub-agent runs along the way are not part of
    /// it. Empty for a head this snapshot cannot place.
    ///
    /// In a snapshot that holds its whole session this is the parent
    /// chain. In a partial one it skips what is not held, so it still
    /// reaches the state entries before the window.
    fn branch(&self, head: &EntryId) -> impl Iterator<Item = &LogEntry> {
        self.branch_at(self.where_is(head))
    }

    /// [`Self::branch`] for the entry at `at`, held or not.
    fn branch_at(&self, at: Option<(usize, u64)>) -> impl Iterator<Item = &LogEntry> {
        let ancestry = self.threads.ancestry(at);
        let upto = at.map_or(0, |(_, seq)| seq);
        self.range(1, upto.saturating_add(1))
            .rev()
            .filter(move |(seq, thread, _)| {
                let mut ancestry = ancestry.iter();
                ancestry.any(|(on, upto)| on == thread && seq <= upto)
            })
            .map(|(_, _, entry)| entry)
    }

    /// Latest user-branch goal on the ancestry ending at `head`, inclusive.
    /// An explicit clear stops inheritance. Meta and sub-agent entries are ignored.
    /// An unknown head or a branch without a goal yields `None`.
    ///
    /// A snapshot answers for an entry its read covers: the head of a
    /// [`ThreadRead`] and the entries after its window's start.
    pub fn goal_at(&self, head: &EntryId) -> Option<GoalRecord> {
        self.goal_from(self.where_is(head)?)
    }

    /// [`Self::goal_at`] for the entry at `at`, held or not.
    fn goal_from(&self, at: (usize, u64)) -> Option<GoalRecord> {
        let mut branch = self.branch_at(Some(at));
        branch.find_map(|entry| match &entry.entry {
            LogEntryKind::GoalChange { goal } if entry.thread == ThreadKind::Main => {
                Some(goal.clone())
            }
            _ => None,
        })?
    }

    /// The id under which this log is listed by `aj list-sessions`.
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// The branch ending at `head`, keeping only `agent`'s own entries
    /// (no meta entry is an agent's), in chronological (root-first) order, wrapped in a
    /// read-only [ThreadHistory] view that can be handed to the model.
    ///
    /// The branch is found by the session's threads and their fork
    /// points (see [`Self::branch`]), not by parent links. A head this
    /// snapshot cannot place yields an empty view.
    ///
    /// A snapshot that does not hold its whole session yields what it
    /// holds of the branch. For the head of a [`ThreadRead`] that is the
    /// state entries and the model context.
    pub fn linearize(&self, head: &EntryId, agent: AgentId) -> ThreadHistory {
        let branch = self.branch(head);
        let branch = branch.filter(|entry| entry.agent() == Some(agent));
        let mut out: Vec<LogEntry> = branch.cloned().collect();
        out.reverse();
        ThreadHistory::from_entries(self.session_id.clone(), out)
    }

    /// The last entry of `agent`'s thread, or `None` if it has none. For
    /// the main agent that is the most recently appended main entry of
    /// the session, on any branch. This does not select the default branch
    /// when resuming. For a sub-agent it is the last entry of its run on
    /// the selected branch (see [`crate::threads::Threads::leaf`]).
    pub fn latest_leaf(&self, agent: AgentId) -> Option<EntryId> {
        let first = self.held.get(&1);
        let first_is_main = first.is_none_or(|(_, entry)| entry.thread == ThreadKind::Main);
        let head = self.head.as_ref().and_then(|id| self.selection(id));
        if let AgentId::Sub(n) = agent {
            let path = self.threads.path(head);
            let index = *self.threads.runs(&path).get(&n)?;
            let run = self.threads.get(index)?;
            let end = path.tip(index, run)?;
            if end < run.tip {
                return self
                    .held
                    .range(..=end)
                    .rev()
                    .find_map(|(_, (i, entry))| (*i == index).then(|| entry.id.clone()));
            }
            return Some(run.tip_id.clone());
        }
        self.threads.leaf(agent, head, first_is_main).cloned()
    }

    /// How many entries this snapshot holds.
    pub fn held(&self) -> usize {
        self.held.len()
    }

    /// One agent's entries on the selected branch, in order: the branch
    /// for the main agent, its run for a sub-agent. `None` where it has
    /// none. Of a [`ThreadRead`]'s snapshot this is what the agent's
    /// transcript is built from.
    pub fn agent_branch(&self, agent: AgentId) -> Option<ThreadHistory> {
        let end = match agent {
            AgentId::Main => self.head.clone(),
            AgentId::Sub(_) => self.latest_leaf(agent),
        };
        end.map(|end| self.linearize(&end, agent))
    }

    /// Model context, including a child's frozen parent prefix. Owned history
    /// remains available through `agent_branch` for recovery and accounting.
    pub fn model_branch(&self, agent: AgentId) -> Option<ThreadHistory> {
        let own = self.agent_branch(agent)?;
        let inherited = own.entries().iter().find(|entry| {
            matches!(
                entry.entry,
                LogEntryKind::SubAgentSpawn {
                    inherit_context: true,
                    ..
                }
            )
        });
        let Some(spawn) = inherited else {
            return Some(own);
        };
        // The child's held spawn resolves the ancestry even when a sparse read
        // retained only selected parent users, not the parent endpoint body.
        let mut entries = self.linearize(&spawn.id, AgentId::Main).entries;
        // The spawn itself is the durable identity of this derived boundary.
        // It is not a second stored message and imports no parent-owned state.
        let mut boundary = spawn.clone();
        let mut message = aj_agent::inherited_context_boundary();
        message.set_id(spawn.id.clone());
        boundary.entry = LogEntryKind::Message { message };
        entries.push(boundary);
        let spawn_id = spawn.id.clone();
        entries.extend(own.entries.into_iter().filter(|entry| entry.id != spawn_id));
        Some(ThreadHistory::from_entries(
            self.session_id.clone(),
            entries,
        ))
    }

    /// What `agent`'s operations on the selected branch reported as usage,
    /// in total: its completed responses and its compactions. A client
    /// sums the same from the entries it is given, so an agent that
    /// starts from this reports the totals a client reads back. A
    /// sub-agent's runs must be held, as a [`ThreadRead`] for it holds
    /// them.
    pub fn usage_reported(&self, agent: AgentId) -> aj_models::types::Usage {
        let mut total = match (agent, self.carried()) {
            (AgentId::Main, Some(carried)) => carried.clone(),
            _ => Default::default(),
        };
        for (seq, entry) in self.shown(1, u64::MAX) {
            if entry.agent() != Some(agent) {
                continue;
            }
            match &entry.entry {
                LogEntryKind::Compaction { usage, .. } => total.accumulate(usage),
                LogEntryKind::Message { message } => {
                    // The window carries what the main agent's responses
                    // before it reported.
                    let carried = agent == AgentId::Main && seq < self.window.from;
                    if let Some(Message::Assistant(response)) = message.as_stored_wire()
                        && response.stop_reason.completed()
                        && !carried
                    {
                        total.accumulate(&response.usage);
                    }
                }
                _ => {}
            }
        }
        total
    }

    /// The usage the main agent's completed responses before the window
    /// reported. `None` for a snapshot that holds its whole session.
    pub fn carried(&self) -> Option<&aj_models::types::Usage> {
        (self.window.from > 1).then_some(&self.window.usage)
    }

    /// Position this snapshot's window on the selected branch starts at.
    /// `1` for one that holds its whole session.
    pub fn window_start(&self) -> u64 {
        self.window.from
    }

    /// The entry the branch this snapshot shows ends at. `None` only
    /// while the main thread is empty. See the `head` field for the full
    /// contract.
    pub fn head(&self) -> Option<&EntryId> {
        self.head.as_ref()
    }

    /// Position of the most recent entry this value knows of, `0` when
    /// there is none.
    pub fn last_seq(&self) -> u64 {
        self.count
    }

    /// Whether this snapshot holds an entry `id`, on any thread or branch.
    ///
    /// [`SessionLog::find`] answers for any entry of the session.
    pub fn contains(&self, id: &EntryId) -> bool {
        self.positions.contains_key(id)
    }

    /// The parent of `id`, `None` both when the snapshot does not hold `id` and
    /// when `id` is a root. Pair with [`Self::contains`] to tell those apart.
    ///
    /// This is what resolves "branch before this message": the head moves to
    /// the message's parent, so the branch replaces the message rather than
    /// continuing after it.
    #[cfg(any(test, feature = "test-support"))]
    pub fn parent_of(&self, id: &EntryId) -> Option<&EntryId> {
        self.get(id)?.parent_id.as_ref()
    }

    /// Total number of entries in the session (across all threads and
    /// branches), held or not.
    pub fn len(&self) -> usize {
        usize::try_from(self.count).expect("log length fits usize")
    }

    /// Whether the session has no entries.
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Look up a held entry by id.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn get(&self, id: &EntryId) -> Option<&LogEntry> {
        let (_, entry) = self.held.get(self.positions.get(id)?)?;
        Some(entry.as_ref())
    }

    /// Returns the held entries in the order they were appended: all of
    /// them for a snapshot that holds its whole session.
    pub fn entries_in_order(&self) -> Vec<&LogEntry> {
        self.held
            .values()
            .map(|(_, entry)| entry.as_ref())
            .collect()
    }

    /// The id of the persisted system-prompt entry, if any. Used as the
    /// parent for the first main-thread entry so the parent
    /// chain remains rooted.
    pub fn system_prompt_id(&self) -> Option<&EntryId> {
        self.system_prompt_entry().map(|e| &e.id)
    }

    /// The last complete environment on the active head's ancestry.
    ///
    /// An explicit empty map differs from absence. Compaction does not affect
    /// this walk. A legacy Meta creation entry supplies the baseline only when
    /// the active path contains no User EnvChange.
    pub fn session_env(&self) -> Option<&BTreeMap<String, String>> {
        self.session_env_at(self.head.as_ref())
    }

    /// The complete environment inherited at `head`, without selecting it.
    /// `None` reads only the legacy Meta baseline. This follows ancestry even
    /// across compaction, with the same absence/empty distinction as
    /// [`Self::session_env`]. An unknown head returns `None`.
    pub fn session_env_at(&self, head: Option<&EntryId>) -> Option<&BTreeMap<String, String>> {
        match head {
            Some(head) => self.session_env_from(self.where_is(head)?),
            None => self.meta_env(),
        }
    }

    /// [`Self::session_env_at`] for the entry at `at`, held or not.
    fn session_env_from(&self, at: (usize, u64)) -> Option<&BTreeMap<String, String>> {
        let on_branch = self
            .branch_at(Some(at))
            .find_map(|entry| match &entry.entry {
                LogEntryKind::EnvChange { env } if entry.thread == ThreadKind::Main => Some(env),
                _ => None,
            });
        on_branch.or_else(|| self.meta_env())
    }

    /// The legacy creation entry's environment.
    fn meta_env(&self) -> Option<&BTreeMap<String, String>> {
        self.held
            .values()
            .find_map(|(_, entry)| match &entry.entry {
                LogEntryKind::EnvChange { env } if entry.thread == ThreadKind::Meta => Some(env),
                _ => None,
            })
    }

    /// The system-prompt entry. A log that has one has it as its first
    /// entry: append and resume both refuse it anywhere else.
    fn system_prompt_entry(&self) -> Option<&LogEntry> {
        let (_, entry) = self.held.get(&1)?;
        Some(entry.as_ref()).filter(|e| matches!(e.entry, LogEntryKind::SystemPrompt { .. }))
    }
}

/// The first surviving user thread and its head. Activity on a fork,
/// including its first pending input, never changes the default.
fn landing(
    threads: &crate::threads::Threads,
    first: Option<&First>,
) -> (Option<usize>, Option<EntryId>) {
    let selected = threads
        .iter()
        .position(|thread| thread.is_branch() && thread.id.is_some());
    (selected, main_head(threads, first, selected))
}

fn main_head(
    threads: &crate::threads::Threads,
    first: Option<&First>,
    selected: Option<usize>,
) -> Option<EntryId> {
    let first_is_main = first.is_none_or(|first| first.main);
    selected.and_then(|index| {
        let thread = threads.get(index)?;
        let ends = match thread.is_empty() {
            true => thread.parent.is_some(),
            false => thread.tip != 1 || first_is_main,
        };
        ends.then(|| thread.tip_id.clone())
    })
}

impl ThreadRead {
    /// [`SessionLog::branch_read`] for the main agent of a stored session
    /// that no log is open on, planned from the store alone: the branch
    /// an open would land on, as the store holds it now.
    ///
    /// It opens nothing and writes nothing. It takes no session lock, so
    /// it also answers for a session another process hosts. An open turn
    /// and a tool call without a result are read as they are stored.
    /// Blocking database I/O.
    ///
    /// A session the database does not hold is refused with
    /// [`SessionError::NotStored`].
    pub fn of_stored(
        persistence: &crate::persistence::ProjectSessions,
        session_id: &str,
    ) -> Result<Self, SessionError> {
        Self::of_stored_selected(persistence, session_id, None)
    }

    /// Plan an explicit Main thread without materializing a runtime or
    /// repairing interrupted work. Named branches with no entries are valid.
    pub fn of_stored_branch(
        persistence: &crate::persistence::ProjectSessions,
        session_id: &str,
        branch: ThreadId,
    ) -> Result<Self, SessionError> {
        Self::of_stored_selected(persistence, session_id, Some(branch))
    }

    fn of_stored_selected(
        persistence: &crate::persistence::ProjectSessions,
        session_id: &str,
        branch: Option<ThreadId>,
    ) -> Result<Self, SessionError> {
        let not_stored = || SessionError::NotStored(session_id.to_owned());
        let store = persistence.sqlite_reader()?.ok_or_else(not_stored)?;
        let _snapshot = store.snapshot()?;
        let metadata = store.session_metadata(session_id)?.ok_or_else(not_stored)?;
        let threads = crate::threads::Threads::stored(store.threads(session_id)?, &store.timeline)?;
        let first = store.entries_at(session_id, &[1])?.pop();
        let first = first.as_ref().map(First::of);
        let (selected, head) = match branch {
            Some(id) => {
                let index = threads.branch(id).ok_or_else(|| {
                    SessionError::InvalidHead(format!("unknown main branch {id}"))
                })?;
                let thread = threads.get(index).expect("validated branch");
                (
                    Some(index),
                    (!thread.tip_id.is_empty()).then(|| thread.tip_id.clone()),
                )
            }
            None => landing(&threads, first.as_ref()),
        };
        let count = metadata.last_seq;
        let plan = selected.zip(head.clone()).and_then(|(index, id)| {
            Some(HistoryPlan {
                session_id: session_id.to_owned(),
                head: (id, index, threads.get(index)?.tip),
                threads: threads.clone(),
                count,
            })
        });
        Ok(Self {
            timeline: store.timeline.clone(),
            database: persistence.sqlite_path(),
            project_id: persistence.project_id().to_owned(),
            session_id: session_id.to_owned(),
            plan,
            stored: true,
            count,
            scope: Scope::Context {
                users: false,
                runs: true,
            },
            head,
            draft: None,
        })
    }

    /// This read of the main agent's branch, widened to the whole
    /// session: every stored entry, then the entries of the draft the
    /// main agent is on. For the tree, the totals and an export.
    pub fn whole(self) -> Self {
        Self {
            scope: Scope::Whole,
            plan: None,
            ..self
        }
    }

    /// The session's aggregate facts, from this read widened to the whole
    /// session (see [`crate::SessionStats`]). Its size is the summed
    /// length of its stored entries, read from their row headers, and
    /// `None` for a session that is not stored. Blocking database I/O on
    /// a connection of its own.
    pub fn stats(self) -> Result<crate::SessionStats, SessionError> {
        let (database, project) = (self.database.clone(), self.project_id.clone());
        let store = match self.stored {
            true => Some(self.store()?),
            false => None,
        };
        let session = self.session_id.clone();
        let whole = self.whole().read_on(store.as_ref())?;
        // A size that cannot be read leaves the facts without one.
        let size = store.and_then(|store| store.entry_bytes(&session).ok());
        Ok(crate::SessionStats::over(&whole, database, project, size))
    }

    /// This read of the main agent's branch, as the read that gives a
    /// client the branch as the store holds it: an attach block or a page
    /// of history (see [`Self::block`] and [`Self::page`]). A draft's
    /// entries are not stored and are in no such read.
    pub fn for_client(self) -> Self {
        Self {
            scope: Scope::Window,
            head: self.plan.as_ref().map(|plan| plan.head.0.clone()),
            draft: None,
            ..self
        }
    }
}

impl SessionLog {
    /// Reserve a fresh session id without storing anything. The session is
    /// a draft until its first input (see the [module docs](self)).
    pub fn create(persistence: &crate::persistence::ProjectSessions) -> Result<Self, SessionError> {
        let sessions_dir = persistence.sessions_dir();
        if !sessions_dir.exists() {
            fs::create_dir_all(sessions_dir)?;
        }

        let session_id = Self::mint_session_id(sessions_dir, uuid::Uuid::now_v7())?;
        let writer = StoreHandle {
            session_id: session_id.clone(),
            store: None,
            stored: false,
            write_state: WriteState::Writable,
            failure_signals: Vec::new(),
            held: SharedHeld::default(),
        };
        let directory = persistence.default_directory()?;
        crate::sqlite::check_directory(&directory)?;
        Ok(Self::open(persistence, writer, directory))
    }

    /// A log of the session `writer` is for, which writes through it and
    /// knows no thread yet. It holds a draft when the writer's main agent
    /// has no thread.
    fn open(
        persistence: &crate::persistence::ProjectSessions,
        writer: StoreHandle,
        working_directory: PathBuf,
    ) -> Self {
        let draft = writer.held().main.is_none().then(Draft::default);
        Self {
            timeline: writer
                .store
                .as_ref()
                .map(|s| s.timeline.clone())
                .unwrap_or_default(),
            session_id: writer.session_id.clone(),
            threads: crate::threads::Threads::default(),
            count: 0,
            head: None,
            first: None,
            held: writer.share_held(),
            store: Arc::new(std::sync::Mutex::new(writer)),
            path: persistence.sqlite_path(),
            project_id: persistence.project_id().to_owned(),
            working_directory,
            foreign: persistence.foreign,
            draft,
            #[cfg(any(test, feature = "test-support"))]
            sqlite_commit_fault: false,
            busy_wait: crate::sqlite::BUSY_TIMEOUT,
            committed: Vec::new(),
            committed_at: None,
        }
    }

    pub fn working_directory(&self) -> &std::path::Path {
        &self.working_directory
    }

    fn restore_directory(
        store: &crate::sqlite::SqliteStore,
        session: &str,
        thread: ThreadId,
        default: Option<&std::path::Path>,
    ) -> Result<PathBuf, SessionError> {
        if let Some(path) = store.thread_directory(session, thread)? {
            crate::sqlite::check_directory(&path)?;
            Ok(path)
        } else {
            let default = default.ok_or_else(|| Self::missing_directory(thread))?;
            crate::sqlite::check_directory(default)?;
            store.adopt_directory(session, thread, default)?;
            Ok(default.to_path_buf())
        }
    }

    fn missing_directory(thread: ThreadId) -> SessionError {
        SessionError::InvalidHead(format!(
            "Thread {thread} has no recorded working directory. Resume it in its original project first."
        ))
    }

    /// Materialize a sibling for execution. Never use this for a cold read.
    pub fn thread_working_directory(&self, thread: ThreadId) -> Result<PathBuf, SessionError> {
        self.branch_index(thread)?;
        let writer = self.store.lock().expect("SQLite mutex poisoned");
        Self::restore_directory(
            writer.writable()?,
            &self.session_id,
            thread,
            (!self.foreign).then_some(self.working_directory.as_path()),
        )
    }

    fn mint_session_id(
        sessions_dir: &std::path::Path,
        mut candidate: uuid::Uuid,
    ) -> Result<String, SessionError> {
        // Reserve even a draft atomically. The writer will acquire this same lock file.
        loop {
            let id = candidate.to_string();
            match crate::lock::claim_session_id(sessions_dir, &id) {
                Ok(()) => return Ok(id),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(SessionError::Io(err)),
            }
            candidate = uuid::Uuid::now_v7();
        }
    }

    /// Open an existing session for append. The caller holds the session's
    /// writer lock. Selects the first surviving user thread in creation order.
    pub fn resume(
        persistence: &crate::persistence::ProjectSessions,
        session_id: &str,
    ) -> Result<Self, SessionError> {
        Self::resume_selected(persistence, session_id, None, true)
    }

    /// Open the shared writer on one explicit user thread, settling only that
    /// thread. Unselected siblings retain their stored turn state. The caller
    /// holds the session writer lock.
    pub fn resume_branch(
        persistence: &crate::persistence::ProjectSessions,
        session_id: &str,
        thread: ThreadId,
    ) -> Result<Self, SessionError> {
        Self::resume_selected(persistence, session_id, Some(thread), true)
    }

    /// Prepare a fork without recovering or changing the source writer's turn.
    pub fn fork_source(
        persistence: &crate::persistence::ProjectSessions,
        session_id: &str,
        thread: ThreadId,
    ) -> Result<Self, SessionError> {
        Self::resume_selected(persistence, session_id, Some(thread), false)
    }

    fn resume_selected(
        persistence: &crate::persistence::ProjectSessions,
        session_id: &str,
        requested: Option<ThreadId>,
        recover: bool,
    ) -> Result<Self, SessionError> {
        if !persistence.in_database(session_id)? {
            return Err(SessionError::NotStored(session_id.into()));
        }
        let store = persistence.sqlite_writer()?;
        // A sibling may commit independently. Keep the timeline, tips and
        // pending rows at one snapshot, then release it before any repair.
        let snapshot = store.snapshot()?;
        let metadata = store
            .session_metadata(session_id)?
            .ok_or_else(|| SessionError::NotStored(session_id.into()))?;
        let threads = crate::threads::Threads::stored(store.threads(session_id)?, &store.timeline)?;
        let first = store.entries_at(session_id, &[1])?.pop();
        let first = first.as_ref().map(First::of);
        let mut waiting: HashMap<_, aj_agent::queue::WaitingList> = HashMap::new();
        for (thread, row) in store.pending(session_id)? {
            if let Some(item) = crate::pending::waiting(row) {
                waiting.entry(thread).or_default().put(item);
            }
        }
        let (selected, head) = match requested {
            None => landing(&threads, first.as_ref()),
            Some(id) => {
                let selected = threads.branch(id).ok_or_else(|| {
                    SessionError::InvalidHead(format!("unknown Main thread {id}"))
                })?;
                (
                    Some(selected),
                    main_head(&threads, first.as_ref(), Some(selected)),
                )
            }
        };
        let main = selected.and_then(|thread| threads.get(thread)?.id);
        drop(snapshot);
        let default = (recover && !persistence.foreign)
            .then(|| persistence.default_directory())
            .transpose()?;
        let directory = match main {
            Some(id) => Self::restore_directory(&store, session_id, id, default.as_deref())?,
            None => default
                .ok_or_else(|| SessionError::Corrupt("stored session has no user thread".into()))?,
        };
        let turn = match main {
            Some(thread_id) => store.turn(session_id, thread_id)?,
            None => crate::TurnState::Idle,
        };
        let held = Held {
            main,
            turns: main.map(|id| (id, turn)).into_iter().collect(),
            waiting,
            ..Default::default()
        };
        let writer = StoreHandle {
            session_id: session_id.to_owned(),
            store: Some(store),
            stored: true,
            write_state: WriteState::Writable,
            failure_signals: Vec::new(),
            held: Arc::new(std::sync::Mutex::new(held)),
        };
        let mut log = Self::open(persistence, writer, directory);
        log.threads = threads;
        log.count = metadata.last_seq;
        log.first = first;
        log.head = head;
        if !recover {
            return Ok(log);
        }
        let read = log.branch_read(AgentId::Main);
        let writer = log.store.lock().expect("SQLite mutex poisoned");
        log.note_runs(&writer);
        if let Some(thread_id) = main {
            let turn = log.settle_turn(&writer, read, AgentId::Main, (turn, thread_id))?;
            writer.held().turns.insert(thread_id, turn);
        }
        drop(writer);
        Ok(log)
    }

    /// Append one entry for `agent`, which names the thread it goes to.
    /// This is the one way an entry is written. Returns the new
    /// entry's [`EntryRef`]: its 1-based position and its id. An entry
    /// that joined a draft has no position yet and reports `0`.
    ///
    /// - The main agent's entry goes to the end of the thread it is on,
    ///   or joins or creates the draft it is on (see below).
    /// - A sub-agent's entry goes to the end of its run on the selected
    ///   branch. A sub-agent the branch shows no run of is refused (see
    ///   [`Self::start_run`]).
    /// - The system prompt and the context it was assembled from are the
    ///   session's, not an agent's thread's: they are appended for the
    ///   main agent and go beside the session's first thread, as meta
    ///   entries.
    ///
    /// Message entries pass through the session storage codec before they are
    /// stored. The caller has transferred ownership, so this can compact
    /// duplicate tool-detail bodies without changing live agent messages.
    /// Other entry kinds are stored unchanged.
    ///
    /// The entry is committed before this returns. The one exception is
    /// a draft (see the [module docs](self)): framing and settings
    /// appended there join it. Work appended there creates the session:
    /// one transaction commits the draft's entries and the entry.
    ///
    /// An append reads no entry back. It is checked against what the log
    /// holds of the session, and the store refuses an entry id the
    /// session already has.
    ///
    /// A database too busy to take the write refuses the append with an
    /// error [`SessionError::is_busy`] recognizes. Nothing changed, in
    /// the store or here, and the append can be made again. Any other
    /// failure of the commit fuses the log.
    ///
    /// NOTE: what is stored is a finished message. A response cut off
    /// before the agent stored its message is absent on resume. An
    /// assistant message that was stored with incomplete content is read
    /// back as it is and treated as authoritative: the log cannot tell a
    /// complete message from a content-truncated one once both are
    /// well-formed JSON.
    /// Two layers keep such a message out of the model's context anyway:
    /// application recovery synthesizes results for dangling calls on resume,
    /// and `aj_models::transform::transform_messages`
    /// drops assistant messages whose `stop_reason` is `Error`/`Aborted`
    /// before each inference. The residual hole (a content-truncated message
    /// persisted with a clean `stop_reason`) is narrow, since a truncated
    /// stream finalizes as a retryable error rather than a clean stop.
    pub fn append(
        &mut self,
        agent: AgentId,
        entry: LogEntryKind,
    ) -> Result<EntryRef, SessionError> {
        // The session's own entries, which no agent's thread holds.
        let meta = matches!(
            entry,
            LogEntryKind::SystemPrompt { .. } | LogEntryKind::Context { .. }
        );
        if meta && agent != AgentId::Main {
            return Err(SessionError::InvalidAppend(
                "a session's own entry is not a sub-agent's".to_string(),
            ));
        }
        self.put((!meta).then_some(agent), None, entry, None)
    }

    /// Append `entry` as a meta entry, whatever its kind: the environment
    /// a session from before environments were branch state was created
    /// with. No current writer stores one.
    #[cfg(any(test, feature = "test-support"))]
    pub fn append_legacy_meta(&mut self, entry: LogEntryKind) -> Result<EntryRef, SessionError> {
        self.put(None, None, entry, None)
    }

    /// Start a run of sub-agent `agent_id` at the stored entry `at`, with
    /// `entry` as the run's first. The run's thread is created in the
    /// transaction that appends the entry. From then on
    /// [`Self::append`] continues the run while the selected branch shows
    /// it.
    pub fn start_run(
        &mut self,
        agent_id: usize,
        at: EntryId,
        entry: LogEntryKind,
    ) -> Result<EntryRef, SessionError> {
        self.put(Some(AgentId::Sub(agent_id)), Some(at), entry, None)
    }

    /// Append `entry` for `agent` (see [`Self::append`]), or as a meta
    /// entry of the session for none. With `start_at` the entry starts a
    /// run of the sub-agent at that stored entry.
    fn put(
        &mut self,
        agent: Option<AgentId>,
        start_at: Option<EntryId>,
        entry: LogEntryKind,
        notification: Option<&AgentMessage>,
    ) -> Result<EntryRef, SessionError> {
        self.put_chain(None, agent, start_at, entry, None, notification)
    }

    /// [`Self::put`], with `then` appended after `entry` on its thread in
    /// the same commit. Returns the last entry written.
    fn put_chain(
        &mut self,
        branch: Option<ThreadId>,
        agent: Option<AgentId>,
        start_at: Option<EntryId>,
        entry: LogEntryKind,
        then: Option<LogEntryKind>,
        notification: Option<&AgentMessage>,
    ) -> Result<EntryRef, SessionError> {
        self.ensure_writable()?;
        if branch.is_some() && agent.is_none() {
            return Err(SessionError::InvalidAppend(
                "session metadata is not branch work".into(),
            ));
        }
        let meta = agent.is_none();
        if matches!(entry, LogEntryKind::SystemPrompt { .. }) && !(meta && self.is_empty()) {
            return Err(SessionError::InvalidAppend(
                "system_prompt must be the root meta entry in an empty log".to_string(),
            ));
        }
        if let LogEntryKind::EnvChange { env } = &entry {
            validate_session_env(env)
                .map_err(|err| SessionError::InvalidAppend(err.to_string()))?;
            let valid = agent == Some(AgentId::Main) || (meta && self.len() == 1);
            if !valid {
                return Err(SessionError::InvalidAppend(
                    "env_change must be user state or the single root-parented meta creation entry"
                        .to_string(),
                ));
            }
        }
        // The thread the entry goes to, and the entry before it there.
        // That one is written as the entry's `parent_id`: a host finds
        // the entry before a message by it (see [`Found::parent_id`]),
        // and the JSONL export carries it. The `thread` and `agent_id`
        // the entry is stored with say whose it is (see
        // [`LogEntry::agent`]).
        let (thread, agent_id, parent_id, target) = match (agent, start_at) {
            (None, _) => {
                // A session that is not stored is its draft. A stored one
                // has a first thread.
                let target = match self.is_durable() {
                    true => Target::Thread(0),
                    false => Target::Draft,
                };
                let parent = self.system_prompt_id().cloned();
                (ThreadKind::Meta, None, parent, target)
            }
            (Some(AgentId::Main), _) => {
                let selected = match branch {
                    Some(branch) => Some(self.branch_index(branch)?),
                    None => self.main_thread(),
                };
                let target = match selected {
                    Some(thread) => Target::Thread(thread),
                    None => Target::Draft,
                };
                let parent = match branch {
                    Some(branch) => self.branch_tip(branch),
                    None => self.end_of(AgentId::Main),
                };
                (ThreadKind::Main, None, parent, target)
            }
            (Some(AgentId::Sub(n)), None) => {
                let run = match branch {
                    Some(branch) => self
                        .threads
                        .owned_runs(Some(self.branch_index(branch)?))
                        .get(&n)
                        .copied(),
                    None => self.runs().get(&n).copied(),
                }
                .ok_or_else(|| {
                    SessionError::InvalidAppend(format!(
                        "sub-agent {n} has no run on this branch to append to"
                    ))
                })?;
                let thread = self.threads.get(run).expect("a thread of this log");
                let parent = Some(thread.tip_id.clone());
                (ThreadKind::Sub, Some(n), parent, Target::Thread(run))
            }
            (Some(AgentId::Sub(n)), Some(at_id)) => {
                if self.drafted(&at_id).is_some() {
                    return Err(SessionError::InvalidAppend(format!(
                        "entry {at_id} is part of a draft, where no sub-agent runs"
                    )));
                }
                let at = self.where_is(&at_id)?.ok_or_else(|| {
                    SessionError::InvalidAppend(format!("parent entry {at_id} not found in log"))
                })?;
                let parent = Some(at_id.clone());
                let target = Target::Run {
                    agent: n,
                    at,
                    at_id,
                };
                (ThreadKind::Sub, Some(n), parent, target)
            }
        };
        if parent_id.is_none() && !self.is_empty() {
            return Err(SessionError::InvalidAppend(
                "log already has a root entry; additional entries must have a parent".to_string(),
            ));
        }

        let mut entry = entry;
        if let LogEntryKind::Message { message } = &mut entry {
            compact_message(message);
        }

        // Adopt the message's own id as the entry id for `Message` entries.
        // This lives in `append` rather than the journal so
        // every writer, repair included, stays consistent. Non-message
        // entries and message entries with no id (deserialized outside the
        // backfill path) get a log-minted id.
        let adopted = match &entry {
            LogEntryKind::Message { message } if !message.id().is_empty() => {
                Some(message.id().to_string())
            }
            _ => None,
        };
        let id = adopted.clone().unwrap_or_else(|| self.mint_id());
        // A duplicate id would name two entries, so we
        // error loudly rather than paper over it. For an adopted 128-bit
        // id, this append collides with probability ~M/2^128 (M = entries
        // already in the log): negligible, not impossible. The store
        // refuses an id the session holds, which is the check for an
        // entry it is given. A draft's are checked here.
        let duplicate = || {
            SessionError::InvalidAppend(format!("duplicate entry id {id}: already present in log"))
        };
        if self.drafted(&id).is_some() {
            return Err(duplicate());
        }
        let entry = Arc::new(LogEntry {
            id: id.clone(),
            parent_id,
            timestamp: Some(Utc::now()),
            thread,
            agent_id,
            entry,
        });

        let on_draft = matches!(target, Target::Draft);
        if on_draft && then.is_some() {
            return Err(SessionError::InvalidAppend(
                "a draft takes one entry at a time".to_string(),
            ));
        }
        if on_draft && !entry.entry.is_work() {
            // The store sees this entry only when the draft is created,
            // so an id the entry brought is looked up now. A refusal then
            // would fail whatever creates the draft, every time.
            if adopted.is_some() && self.where_is(&id)?.is_some() {
                return Err(duplicate());
            }
            let writer = Arc::clone(&self.store);
            let writer = writer.lock().expect("SQLite mutex poisoned");
            writer.ensure_writable()?;
            if entry.thread == ThreadKind::Main {
                self.head = Some(id.clone());
            }
            let draft = self.draft.as_mut().expect("the main agent is on a draft");
            draft.entries.push(entry);
            return Ok(EntryRef { seq: 0, id });
        }
        // The write creates the draft when it is for it, and when the
        // draft holds entries (see [`Self::write`]).
        let mut entries = vec![entry];
        if let Some(then) = then {
            entries.push(Arc::new(LogEntry {
                id: self.mint_id(),
                parent_id: Some(id.clone()),
                timestamp: Some(Utc::now()),
                thread,
                agent_id,
                entry: then,
            }));
        }
        match self.write_to(
            branch,
            Some((&entries, target)),
            notification.map(|notice| aj_agent::queue::Waiting::TaskNotification(notice.clone())),
        ) {
            Ok(()) => {}
            Err(SessionError::Sqlite(SqliteError::EntryExists { .. })) => return Err(duplicate()),
            // Whoever asked ended a run that had ended. Nothing was
            // written, and the log is as good as before.
            Err(SessionError::Sqlite(error @ SqliteError::RunEnded { .. })) => {
                return Err(SessionError::InvalidAppend(error.to_string()));
            }
            Err(error) => return Err(error),
        }
        let last = entries.pop().expect("an entry was written");
        Ok(EntryRef {
            seq: self.count,
            id: last.id.clone(),
        })
    }

    /// The stored thread the main agent is at the end of, `None` on a
    /// draft.
    fn main_thread(&self) -> Option<usize> {
        let main = self.held().main?;
        self.threads.thread_of(main)
    }

    /// The draft's entry with this id, when the main agent is on a draft
    /// that holds one.
    fn drafted(&self, id: &EntryId) -> Option<&LogEntry> {
        let mut entries = self.draft.iter().flat_map(|draft| draft.entries.iter());
        entries.find(|entry| entry.id == *id).map(Arc::as_ref)
    }

    /// The thread and position of the stored entry `id`. Answered from
    /// the threads for the last entry of one, and by a point read of the
    /// store's index for any other. `None` for an entry of a draft and for
    /// one the session does not have.
    fn where_is(&self, id: &EntryId) -> Result<Option<(usize, u64)>, SessionError> {
        if let Some(at) = self.threads.tip(id) {
            return Ok(Some(at));
        }
        Ok(self.find(id)?.and_then(|found| found.at))
    }

    /// The selected Main thread's stored tip, by thread and position. `None` before
    /// its first committed entry.
    fn head_at(&self) -> Option<(usize, u64)> {
        self.head.as_ref()?;
        let thread = self.main_thread()?;
        Some((thread, self.threads.get(thread)?.tip))
    }

    /// Runs owned by the selected Main thread, not merely visible in history.
    fn runs(&self) -> HashMap<usize, usize> {
        self.threads.owned_runs(self.main_thread())
    }

    /// Whether the selected branch owns this sub-agent's execution. Inherited
    /// runs remain readable, but a new fork owns none of its ancestor's work.
    pub fn owns_sub_agent(&self, n: usize) -> bool {
        self.held().thread(AgentId::Sub(n)).is_some()
    }

    /// Hold original Main's owned runs for reads that cannot wait for the
    /// log (see [`Held::owned_runs`]). Called under the connection lock
    /// when opening the session or committing a new run.
    fn note_runs(&self, writer: &StoreHandle) {
        let runs = self.runs().into_iter();
        let runs = runs.filter_map(|(agent, thread)| Some((agent, self.threads.get(thread)?.id?)));
        let main = writer.held().main;
        if let Some(main) = main {
            writer.held().owned_runs.insert(main, runs.collect());
        }
    }

    /// The last entry of `agent`'s thread on the selected branch: the
    /// head for the main agent, the end of its run for a sub-agent (see
    /// [`Self::latest_leaf`]). The system prompt for a thread without an
    /// entry.
    fn end_of(&self, agent: AgentId) -> Option<EntryId> {
        let leaf = match agent {
            AgentId::Main => self.head.clone(),
            AgentId::Sub(_) => self.latest_leaf(agent),
        };
        leaf.or_else(|| self.system_prompt_id().cloned())
    }

    /// One transaction of the session: create what the draft is for,
    /// append `entries` in order to the thread their target names, and save `input`
    /// (a prompt or notification) as the main agent's pending work. Then move the threads' ends to the
    /// positions the store answers. Nothing changes here unless the
    /// transaction commits, so a refusal leaves the draft as it was.
    ///
    /// The draft is created when the write is for it: `entries` go to it,
    /// or `input` is its first. The session when the store does not hold
    /// it, the thread, and the draft's entries are then written first, and the
    /// main agent is on the thread from then on. A draft that holds
    /// entries is also created by any other write, so its entries are
    /// stored before anything that was appended after them.
    fn write(
        &mut self,
        entries: Option<(&[Arc<LogEntry>], Target)>,
        input: Option<aj_agent::queue::Waiting>,
    ) -> Result<(), SessionError> {
        self.write_to(None, entries, input)
    }

    fn write_to(
        &mut self,
        branch: Option<ThreadId>,
        entries: Option<(&[Arc<LogEntry>], Target)>,
        input: Option<aj_agent::queue::Waiting>,
    ) -> Result<(), SessionError> {
        let shared = Arc::clone(&self.store);
        let mut shared = shared.lock().expect("SQLite mutex poisoned");
        shared.ensure_writable()?;
        let creates = branch.is_none()
            && self.draft.as_ref().is_some_and(|draft| {
                matches!(entries, Some((_, Target::Draft))) || !draft.entries.is_empty()
            });
        let appending = entries.is_some();
        match self.write_locked(&mut shared, branch, entries, input) {
            Ok(()) => Ok(()),
            Err(error @ (SqliteError::EntryExists { .. } | SqliteError::RunEnded { .. })) => {
                Err(error.into())
            }
            // A rejected draft or pending-input edit fails only that action.
            // Busy appends can be retried without ending the session.
            Err(error) if !appending || creates || error.is_busy() => Err(error.into()),
            Err(error) => Err(shared.fail(error)),
        }
    }

    fn write_locked(
        &mut self,
        shared: &mut StoreHandle,
        branch: Option<ThreadId>,
        entries: Option<(&[Arc<LogEntry>], Target)>,
        input: Option<aj_agent::queue::Waiting>,
    ) -> Result<(), SqliteError> {
        let for_draft = input
            .as_ref()
            .is_some_and(|item| matches!(item, aj_agent::queue::Waiting::Input(..)))
            || matches!(entries, Some((_, Target::Draft)));
        let ends_run = entries.as_ref().is_some_and(|(entries, _)| {
            let ends =
                |entry: &Arc<LogEntry>| matches!(entry.entry, LogEntryKind::SubAgentEnd { .. });
            entries.iter().any(ends)
        });
        let draft = self.draft.as_ref().filter(|_| branch.is_none());
        let draft = draft.filter(|draft| for_draft || !draft.entries.is_empty());
        if shared.store.is_none() {
            let mut store = crate::sqlite::SqliteStore::open_project(&self.path, &self.project_id)?;
            store.timeline = self.timeline.clone();
            store.set_busy_timeout(self.busy_wait)?;
            shared.store = Some(store);
        }
        let store = shared.store.as_ref().expect("opened above");
        #[cfg(any(test, feature = "test-support"))]
        if self.sqlite_commit_fault {
            store.refuse_entry_writes();
        }
        let session = &self.session_id;
        let now = Utc::now();
        let mut write = match draft {
            Some(draft) if !shared.stored => store.begin_session(session, &draft.annotations, now),
            _ if !shared.stored => Err(SqliteError::SessionNotFound(session.clone())),
            _ => store.begin(session, now),
        }?;
        let stored = |thread: usize| {
            let thread = self.threads.get(thread).and_then(|thread| thread.id);
            thread.expect("a write names a stored thread")
        };
        let created = match draft {
            Some(draft) => {
                let thread = write.root_in(&self.working_directory)?;
                let entries: Vec<&LogEntry> = draft.entries.iter().map(Arc::as_ref).collect();
                Some((thread, write.append(thread, &entries)?))
            }
            None => None,
        };
        let appended = match &entries {
            Some((entries, target)) => {
                let thread = match target {
                    Target::Thread(thread) => stored(*thread),
                    Target::Draft => created.as_ref().expect("the draft is created").0,
                    Target::Run { agent, at, .. } => write.start_run(*agent, stored(at.0), at.1)?,
                };
                if ends_run {
                    write.expect_open_run(thread)?;
                }
                let entries: Vec<&LogEntry> = entries.iter().map(Arc::as_ref).collect();
                Some((thread, write.append(thread, &entries)?))
            }
            None => None,
        };
        let mut saved = None;
        if let Some(item) = input {
            // A child report belongs to the Main thread that spawned it,
            // not whichever branch the user happens to be viewing now.
            let parent = match entries {
                Some((_, Target::Thread(run))) if ends_run => {
                    let parent = self
                        .threads
                        .get(run)
                        .and_then(|run| run.parent)
                        .ok_or_else(|| {
                            SqliteError::Invalid("a sub-agent run has no parent".into())
                        })?;
                    Some(stored(parent.0))
                }
                _ => None,
            };
            let thread = parent
                .or_else(|| created.as_ref().map(|(thread, _)| *thread))
                .or(branch)
                .or_else(|| shared.held().main)
                .ok_or_else(|| SqliteError::NoThread("the main agent".into()))?;
            let row = crate::pending::row(&item)?;
            let thread = write.save_pending((AgentId::Main, thread), &row)?;
            saved = thread.map(|thread| (thread, item));
        }
        self.committed_at = Some(write.commit()?.updated_at);

        if let Some((thread, _)) = &created {
            let _ = draft
                .expect("the write created this draft")
                .binding
                .set(*thread);
        }

        // The write is committed. Memory follows the store's answer.
        // What the host holds changes in one step, before the store is
        // called again.
        {
            let mut held = shared.held();
            if let Some((thread, item)) = saved {
                held.hold(thread, item);
            }
            // An entry that carries the id of a pending row delivered it.
            if let (Some((entries, _)), Some((thread, _))) = (&entries, &appended) {
                for entry in entries.iter() {
                    held.let_go(*thread, &entry.id);
                }
            }
            if let Some((thread, landed)) = &created {
                held.main = Some(*thread);
                held.turns.insert(*thread, crate::TurnState::Idle);
                for landed in landed {
                    note_turn(&mut held, *thread, false, landed.turn);
                }
            }
            if let (Some((entries, _)), Some((thread, landed))) = (&entries, &appended) {
                for (entry, landed) in entries.iter().zip(landed) {
                    let sub = entry.thread == ThreadKind::Sub;
                    note_turn(&mut held, *thread, sub, landed.turn);
                }
            }
        }
        let mut main = None;
        if let Some((thread, landed)) = created {
            let draft = self.draft.take().expect("checked above");
            let threads = &mut self.threads;
            let index = threads.start(AgentId::Main, Some(thread), None, String::new());
            shared.stored = true;
            for (entry, landed) in draft.entries.into_iter().zip(landed) {
                self.land(index, &entry, landed.seq);
                self.committed.push((landed.seq, index, entry));
            }
            main = Some(index);
        }
        let mut started = main.is_some();
        if let (Some((entries, target)), Some((thread, landed))) = (entries, appended) {
            let index = match target {
                Target::Thread(index) => index,
                Target::Draft => main.expect("the draft is created"),
                Target::Run { agent, at, at_id } => {
                    started = true;
                    let threads = &mut self.threads;
                    threads.start(AgentId::Sub(agent), Some(thread), Some(at), at_id)
                }
            };
            for (entry, landed) in entries.iter().zip(landed) {
                self.land(index, entry, landed.seq);
                self.committed.push((landed.seq, index, Arc::clone(entry)));
            }
        }
        if started {
            if let Some(branch) = branch {
                self.note_bound_runs(shared, branch)?;
            } else {
                self.note_runs(shared);
            }
        }
        Ok(())
    }

    /// Note that the store committed `entry` at position `seq` of
    /// `thread`.
    fn land(&mut self, thread: usize, entry: &LogEntry, seq: u64) {
        self.threads.land(thread, entry, seq);
        if entry.thread == ThreadKind::Main && self.main_thread() == Some(thread) {
            self.head = Some(entry.id.clone());
        }
        if seq == 1 {
            self.first = Some(First::of(entry));
        }
        self.count = seq;
    }

    /// Whether the initial session is still a draft the store does not have.
    #[cfg(any(test, feature = "test-support"))]
    pub fn is_draft(&self) -> bool {
        self.draft.is_some()
    }

    /// Change `agent`'s pending input and return the text a withdrawal
    /// removed (see [`aj_agent::queue::QueueEdit`] for the rules). The
    /// change is committed before what waits for the agent changes, so an
    /// accepted input is one a later host still has and a withdrawn one is
    /// gone. An error means nothing changed. A database too busy to take
    /// the write reports [`SessionError::is_busy`].
    ///
    /// Original Main's first input creates the session and is saved with
    /// its draft entries in one transaction.
    ///
    /// This is the only way an input changes. It needs the log, as a
    /// drain does (see [`Self::next_waiting`]), so neither comes between
    /// the other's read and its commit.
    pub fn edit_input(
        &mut self,
        agent: AgentId,
        edit: aj_agent::queue::QueueEdit<'_>,
    ) -> Result<Option<String>, SessionError> {
        use aj_agent::queue::Waiting;
        let before = self.waiting(agent).input();
        let id = before.as_ref().map(|(_, input)| input.id.clone());
        let (after, taken) = edit.apply(before.clone());
        match (after, id) {
            (after, _) if after == before => {}
            (Some((kind, input)), _) => {
                let item = Waiting::Input(kind, input);
                if self.draft.is_some() && agent == AgentId::Main {
                    self.ensure_writable()?;
                    // A refused creation wrote nothing, so it fails the
                    // action it was for and the log stays writable, as
                    // after a refused save of pending work or of a turn
                    // state.
                    self.write(None, Some(item))?;
                } else {
                    self.writer().save_pending(agent, item)?;
                }
            }
            (None, Some(id)) => {
                let writer = self.writer();
                let thread = writer.held().owner(agent)?.1;
                writer.forget_pending(thread, &id)?
            }
            (None, None) => {}
        }
        Ok(taken)
    }

    /// What waits for `agent` on its thread of the selected branch.
    /// Nothing for the main agent on a draft. Reads no database.
    pub fn waiting(&self, agent: AgentId) -> aj_agent::queue::WaitingList {
        self.held().waiting(agent)
    }

    /// The message the oldest item of `kind` that waits for `agent`
    /// becomes. Appending it delivers the item: the append's transaction
    /// removes the item's row, and it stops waiting once that commits.
    pub fn next_waiting(
        &self,
        agent: AgentId,
        kind: aj_agent::queue::WaitingKind,
    ) -> Option<aj_agent::message::AgentMessage> {
        let waiting = self.waiting(agent);
        waiting.next(kind).cloned().map(|item| item.into_message())
    }

    /// Note that this process runs `agent`'s turn from now on. Nothing is
    /// stored: the turn's first entry stores it as working (see
    /// [`crate::turn`]). A turn this log read as interrupted is
    /// stored as working already, and is no longer interrupted. A stopped
    /// agent stays stopped until that first entry.
    pub fn start_turn(&mut self, agent: AgentId) {
        // Under the connection's lock, as every change of what is held.
        let writer = self.store.lock().expect("SQLite mutex poisoned");
        let mut held = writer.held();
        let held = &mut *held;
        let thread = held.thread(agent);
        let turn = thread.and_then(|thread| held.turns.get_mut(&thread));
        if let Some(turn) = turn
            && *turn == crate::TurnState::Interrupted
        {
            *turn = crate::TurnState::Working;
        }
    }

    /// Set how long a write of this log waits, blocking its thread, for
    /// another connection's lock on the database before it fails as busy
    /// (see [`SessionError::is_busy`]). Five seconds unless set.
    pub fn set_busy_wait(&mut self, wait: std::time::Duration) -> Result<(), SessionError> {
        if wait == self.busy_wait {
            return Ok(());
        }
        let writer = self.store.lock().expect("SQLite mutex poisoned");
        if let Some(store) = &writer.store {
            store.set_busy_timeout(wait)?;
        }
        self.busy_wait = wait;
        Ok(())
    }

    /// The draft the main agent is on as a read returns it, `None` when
    /// it is on none.
    fn draft_read(&self) -> Option<DraftRead> {
        let draft = self.draft.as_ref()?;
        Some(draft.entries.clone())
    }

    /// The read that yields the whole session as a snapshot: every stored
    /// entry, then the entries of the draft the main agent is on. For the
    /// tree, the totals and an export. The read takes no lock on the log,
    /// so a caller can run it off the async threads.
    pub fn whole(&self) -> ThreadRead {
        self.branch_read(AgentId::Main).whole()
    }

    /// The plan of a read of the branch ending at the stored entry `id`,
    /// which sits at `at`.
    fn plan(&self, id: &EntryId, at: (usize, u64)) -> HistoryPlan {
        HistoryPlan {
            session_id: self.session_id.clone(),
            threads: self.threads.clone(),
            head: (id.clone(), at.0, at.1),
            count: self.count,
        }
    }

    /// The plan of a read of the branch the main agent is on, as far as
    /// the store holds it. `None` while there is no stored entry to select
    /// a branch by.
    fn head_plan(&self) -> Option<HistoryPlan> {
        let at = self.head_at()?;
        let id = self.head.clone()?;
        Some(self.plan(&id, at))
    }

    /// The read that gives a client the selected branch as the store holds
    /// it now: an attach block or a page of history (see
    /// [`ThreadRead::block`] and [`ThreadRead::page`]). Planned here, under
    /// the log lock, from the threads' last positions. The read itself
    /// takes no lock on the log, so a caller runs it off the async threads
    /// while the session goes on committing. A draft's entries are not
    /// stored and are in no such read.
    pub fn client_read(&self) -> ThreadRead {
        self.branch_read(AgentId::Main).for_client()
    }

    /// The read of what `agent` continues from on the selected branch:
    /// what its transcript, settings, usage and Code Mode values are
    /// built from (see [`LogSnapshot::agent_branch`]).
    ///
    /// For the main agent that is the branch from where its model
    /// context starts, with the state entries before it, and then the
    /// entries of the draft it is on. The snapshot also answers for the
    /// goal and the environment at its head. For a sub-agent it is its
    /// runs on the branch, whole.
    ///
    /// Planned here, under the log lock. The read itself takes no lock on
    /// the log, so a caller can run it off the async threads.
    pub fn branch_read(&self, agent: AgentId) -> ThreadRead {
        let (scope, draft) = match agent {
            AgentId::Main => (
                Scope::Context {
                    users: false,
                    runs: true,
                },
                self.draft_read(),
            ),
            AgentId::Sub(n) => (
                Scope::Runs {
                    agent: n,
                    users: false,
                },
                None,
            ),
        };
        ThreadRead {
            timeline: self.timeline.clone(),
            database: self.path.clone(),
            project_id: self.project_id.clone(),
            session_id: self.session_id.clone(),
            plan: self.head_plan(),
            stored: self.is_durable(),
            count: self.count,
            scope,
            head: self.head.clone(),
            draft,
        }
    }

    /// [`Self::branch_read`] for the main agent as it would be at the
    /// stored entry `entry`, without moving it there. `None` for an entry
    /// the store does not hold.
    pub fn branch_read_at(&self, entry: &EntryId) -> Result<Option<ThreadRead>, SessionError> {
        let at = self.where_is(entry)?;
        Ok(at.map(|at| self.read_at(entry, at)))
    }

    /// [`Self::branch_read_at`] for the entry `id` that sits at `at`.
    fn read_at(&self, id: &EntryId, at: (usize, u64)) -> ThreadRead {
        ThreadRead {
            timeline: self.timeline.clone(),
            database: self.path.clone(),
            project_id: self.project_id.clone(),
            session_id: self.session_id.clone(),
            plan: Some(self.plan(id, at)),
            stored: true,
            count: self.count,
            scope: Scope::Context {
                users: false,
                runs: true,
            },
            head: Some(id.clone()),
            draft: None,
        }
    }

    /// Run `read` on this log's own connection. Blocking database I/O,
    /// for a caller that is off the async threads already or whose read
    /// is small. Any other runs [`ThreadRead::read`] elsewhere.
    pub fn read(&self, read: ThreadRead) -> Result<LogSnapshot, SessionError> {
        let writer = self.store.lock().expect("SQLite mutex poisoned");
        Ok(Self::read_with(&writer, read)?)
    }

    /// [`Self::read`] with the connection in hand.
    fn read_with(writer: &StoreHandle, read: ThreadRead) -> Result<LogSnapshot, SqliteError> {
        read.read_on(writer.store.as_ref().filter(|_| writer.stored))
    }

    /// [`Self::branch_read`], run on this log's own connection (see
    /// [`Self::read`]).
    pub fn branch(&self, agent: AgentId) -> Result<LogSnapshot, SessionError> {
        self.read(self.branch_read(agent))
    }

    /// What settings, the goal and the environment at the head are read
    /// from, read on this log's own connection (see [`Self::read`]). The
    /// read is of the branch's state entries, which are few.
    pub fn state(&self) -> Result<LogSnapshot, SessionError> {
        self.read(self.branch_read(AgentId::Main).state_only())
    }

    /// What the goal at the head of the selected branch has used so far,
    /// summed over what is stored (see [`GoalUsage`]). Zero for a branch
    /// without a goal and for a session that is not stored. Blocking
    /// database I/O, as [`Self::read`] is.
    pub fn goal_usage(&self) -> Result<GoalUsage, SessionError> {
        let writer = self.store.lock().expect("SQLite mutex poisoned");
        let store = writer.store.as_ref().filter(|_| writer.stored);
        match (self.head_plan(), store) {
            (Some(plan), Some(store)) => Ok(plan.goal_usage(store)?),
            _ => Ok(GoalUsage::default()),
        }
    }

    /// The whole session, read on a connection of its own. Blocking
    /// database I/O that grows with the session: for tests and tools.
    #[cfg(any(test, feature = "test-support"))]
    pub fn all(&self) -> LogSnapshot {
        self.whole().read().expect("read the whole session")
    }

    /// The session's system prompt, if one was recorded when it was
    /// created. Read from the store, where it is the first entry: a
    /// point read. A draft holds its own.
    pub fn system_prompt(&self) -> Result<Option<String>, SessionError> {
        let text = |entry: &LogEntry| match &entry.entry {
            LogEntryKind::SystemPrompt { text } => Some(text.clone()),
            _ => None,
        };
        if self.count == 0 {
            let first = self.draft.as_ref().and_then(|draft| draft.entries.first());
            return Ok(first.and_then(|entry| text(entry)));
        }
        if !self.first.as_ref().is_some_and(|first| first.system_prompt) {
            return Ok(None);
        }
        let writer = self.store.lock().expect("SQLite mutex poisoned");
        let Some(store) = writer.store.as_ref() else {
            return Ok(None);
        };
        let first = store.entries_at(&self.session_id, &[1])?.pop();
        Ok(first.as_ref().and_then(text))
    }

    /// The notice a draft opens with: the context a new session was
    /// assembled from. `None` when the main agent is on no draft or the
    /// draft holds no such entry.
    ///
    /// A draft's entries are not stored, so a client is given none of
    /// them. This is the one thing of a draft's entries a client shows
    /// before the draft is created, and a host says it as state. Once the
    /// draft is created, its `Context` entry shows the notice.
    pub fn draft_context(&self) -> Option<String> {
        let entries = self.draft.as_ref()?.entries.iter();
        entries.rev().find_map(|entry| match &entry.entry {
            LogEntryKind::Context { context } => Some(context.notice()),
            _ => None,
        })
    }

    /// Take what this log committed since the last call: every entry
    /// with its position and thread, in commit order. The journal
    /// publishes it with the stored timestamp of the last commit.
    pub(crate) fn take_committed(&mut self) -> Option<(Entries, DateTime<Utc>)> {
        let committed = std::mem::take(&mut self.committed);
        let at = self.committed_at.take();
        (!committed.is_empty()).then(|| {
            (
                entries_of(&self.threads, committed),
                at.expect("entries have a commit timestamp"),
            )
        })
    }

    /// Look up any entry of the session by id: a draft's from the draft,
    /// any other by a point read of the store.
    pub fn find(&self, id: &EntryId) -> Result<Option<Found>, SessionError> {
        if let Some(entry) = self.drafted(id) {
            // A draft holds entries of the main agent and, for a
            // session, the meta entries that start it.
            let meta = entry.thread == ThreadKind::Meta;
            return Ok(Some(Found {
                parent_id: entry.parent_id.clone(),
                can_be_head: !meta || self.system_prompt_id() == Some(id),
                meta,
                user_message: entry.entry.message_type() == Some("user"),
                at: None,
            }));
        }
        let store = self.store.lock().expect("SQLite mutex poisoned");
        let Some(store) = store.store.as_ref().filter(|_| store.stored) else {
            return Ok(None);
        };
        let Some(located) = store.locate(&self.session_id, id)? else {
            return Ok(None);
        };
        let thread = self.threads.thread_of(located.thread).ok_or_else(|| {
            SqliteError::Invalid(format!(
                "session {:?} changed while it was read",
                self.session_id
            ))
        })?;
        let at = (thread, located.seq);
        let owner = self.threads.get(at.0).map(|thread| thread.owner);
        // The system prompt is the only meta entry a branch can start at.
        let can_be_head =
            owner == Some(AgentId::Main) && (!located.meta || self.system_prompt_id() == Some(id));
        Ok(Some(Found {
            parent_id: located.parent_id,
            can_be_head,
            meta: located.meta,
            user_message: located.kind == "user",
            at: Some(at),
        }))
    }

    /// The log's write connection, for the journal, which closes it and
    /// writes through it what cannot wait for the log lock.
    pub(crate) fn share_writer(&self) -> SharedStore {
        Arc::clone(&self.store)
    }

    /// What the host holds of its threads, for the journal, which
    /// answers what waits for an agent without waiting for a write.
    pub(crate) fn share_held(&self) -> SharedHeld {
        Arc::clone(&self.held)
    }

    /// The write connection, locked for one write.
    fn writer(&self) -> std::sync::MutexGuard<'_, StoreHandle> {
        self.store.lock().expect("SQLite mutex poisoned")
    }

    /// What the host holds of its threads, locked for a memory access
    /// (see [`Held`]).
    fn held(&self) -> std::sync::MutexGuard<'_, Held> {
        self.held.lock().expect("held state mutex poisoned")
    }

    /// The state of `agent`'s turn (see [`crate::turn`]). A sub-agent's
    /// is that of its run on the selected branch as this process stored
    /// or picked it up, and idle before either. Reads no database.
    pub fn turn(&self, agent: AgentId) -> crate::TurnState {
        self.held().turn_of(agent)
    }

    /// Store `turn` for `agent`, for a turn that ends without an entry
    /// that says so. A refused save leaves the state as it was. An agent
    /// without a thread holds no turn, so storing it as working is an
    /// error. A hosted session stores a turn's end through its journal
    /// (see [`crate::Journal::set_turn`]), which does not wait for the
    /// log.
    pub fn set_turn(&self, agent: AgentId, turn: crate::TurnState) -> Result<(), SessionError> {
        self.writer().set_turn(agent, turn)
    }

    /// Save a task notification for `owner` that no task record accounts
    /// for, under the notification's id, and hold it as waiting for the
    /// owner's agent. Saving it again replaces the earlier copy, and one
    /// whose entry the session holds was delivered and is not saved
    /// again. So a caller that derives the id from what the notification
    /// reports can repeat the save without the notification being
    /// delivered twice.
    pub fn save_task_notification(
        &self,
        owner: AgentId,
        notification: &AgentMessage,
    ) -> Result<(), SessionError> {
        let item = aj_agent::queue::Waiting::TaskNotification(notification.clone());
        self.writer().save_pending(owner, item)
    }

    /// End task `id` of `owner`: remove its record, if it has one, and
    /// save its notification in one transaction, then hold the
    /// notification as waiting for the owner's agent. On an error nothing
    /// happened.
    pub fn finish_task(
        &self,
        id: usize,
        owner: AgentId,
        notification: &AgentMessage,
    ) -> Result<(), SessionError> {
        self.writer().finish_task(id, owner, notification)
    }

    /// The highest task id this session minted, zero when it has minted
    /// none.
    pub fn last_task_id(&self) -> Result<usize, SessionError> {
        self.writer().last_task_id()
    }

    /// `agent`'s task records on its thread of the selected
    /// branch. None where it has no thread.
    pub fn restore_tasks(&self, agent: AgentId) -> Result<Vec<crate::TaskRecord>, SessionError> {
        // The held state is let go before the store is locked (see [`Held`]).
        let thread = self.held().thread(agent);
        match thread {
            Some(thread_id) => self.writer().tasks_of(agent, thread_id),
            None => Ok(Vec::new()),
        }
    }

    /// The sub-agents owned by the selected Main thread whose thread
    /// holds something an earlier process left: a task record, saved
    /// pending work, or a turn that is not stored as idle. In ascending order.
    pub fn sub_agents_with_work(&self) -> Result<Vec<LeftSubAgent>, SessionError> {
        let runs = self.runs();
        let writer = self.store.lock().expect("SQLite mutex poisoned");
        let Some(store) = writer.store.as_ref() else {
            return Ok(Vec::new());
        };
        let threads = &self.threads;
        let mut found = BTreeMap::new();
        for (thread_id, working) in store.sub_threads_with_work(&self.session_id)? {
            // A thread of another branch, or one that started after
            // the threads were read, is not this branch's to pick up.
            let Some(index) = threads.thread_of(thread_id) else {
                continue;
            };
            let run = threads.get(index).expect("a thread of this log");
            if let AgentId::Sub(agent_id) = run.owner
                && runs.get(&agent_id) == Some(&index)
            {
                found.insert(agent_id, LeftSubAgent { agent_id, working });
            }
        }
        Ok(found.into_values().collect())
    }

    /// The session's own storage fingerprint, not the shared database's size
    /// or modification time. Other sessions cannot change this answer.
    /// `None` for a session that is not stored.
    pub fn storage_metadata(&self) -> Result<Option<crate::SessionMetadata>, SessionError> {
        let writer = self.store.lock().expect("SQLite mutex poisoned");
        let Some(store) = writer.store.as_ref().filter(|_| writer.stored) else {
            return Ok(None);
        };
        Ok(store
            .session_metadata(self.session_id())?
            .map(|m| crate::SessionMetadata::new(m.id, m.updated_at, m.last_seq)))
    }

    /// Set or clear original Main's label, which is expected to have been
    /// through [`crate::tag::normalize_tag`]. The caller holds the session's
    /// writer lock.
    ///
    /// A stored Main's label is committed before this returns. A new session
    /// keeps it in its draft, which is stored with the
    /// session's first input, so an abandoned session leaves nothing behind.
    pub fn set_tag(&mut self, tag: Option<&str>) -> Result<(), SessionError> {
        let writer = self.store.lock().expect("SQLite mutex poisoned");
        writer.ensure_writable()?;
        if let Some(store) = writer.store.as_ref().filter(|_| writer.stored) {
            store.set_tag(&self.session_id, tag)?;
        } else {
            crate::sqlite::validate_tag(tag)?;
            let draft = self
                .draft
                .as_mut()
                .expect("a session not stored is a draft");
            draft.annotations.tag = tag.map(str::to_owned);
        }
        Ok(())
    }

    /// Name a stored Main thread through this session's writer without
    /// binding or recovering it. The caller holds the session writer lock.
    pub fn set_branch_tag(&mut self, id: ThreadId, tag: Option<&str>) -> Result<(), SessionError> {
        Ok(self
            .writer()
            .writable()?
            .set_branch_tag(&self.session_id, id, tag)?)
    }

    /// Archive a stored Main thread without settling its turn or pending work.
    /// The caller holds the session writer lock.
    pub fn set_branch_archived(
        &mut self,
        id: ThreadId,
        archived: bool,
    ) -> Result<(), SessionError> {
        Ok(self
            .writer()
            .writable()?
            .set_branch_archived(&self.session_id, id, archived)?)
    }

    /// Set or clear the session's archive marker. Stored like
    /// [`Self::set_tag`] stores a label.
    pub fn set_archived(&mut self, archived: bool) -> Result<(), SessionError> {
        let writer = self.store.lock().expect("SQLite mutex poisoned");
        writer.ensure_writable()?;
        if let Some(store) = writer.store.as_ref().filter(|_| writer.stored) {
            store.set_archived(&self.session_id, archived)?;
        } else {
            let draft = self
                .draft
                .as_mut()
                .expect("a session not stored is a draft");
            draft.annotations.archived = archived;
        }
        Ok(())
    }

    fn ensure_writable(&self) -> Result<(), SessionError> {
        self.writer().ensure_writable()
    }

    fn mint_id(&self) -> EntryId {
        loop {
            let id = uuid::Uuid::now_v7().to_string();
            if self.drafted(&id).is_none() {
                return id;
            }
        }
    }

    /// What the `stored` state of `agent`'s turn means for this log, which
    /// has come to be on its thread and is not running the turn.
    ///
    /// A turn stored as working was abandoned by its process. It reads as
    /// [`crate::TurnState::Interrupted`] when the thread leaves input the
    /// model never answered: its last message is not a completed assistant
    /// message, or a tool call has no result, which a repair answers.
    /// Otherwise the process ended between the answer and the mark, and the
    /// turn is stored idle here.
    ///
    /// Only a turn stored as working runs `read`, which is of what the
    /// agent continues from there, on this log's connection.
    fn settle_turn(
        &self,
        writer: &StoreHandle,
        read: ThreadRead,
        agent: AgentId,
        stored: (crate::TurnState, ThreadId),
    ) -> Result<crate::TurnState, SessionError> {
        let (crate::TurnState::Working, thread_id) = stored else {
            return Ok(stored.0);
        };
        let snapshot = Self::read_with(writer, read)?;
        let branch = snapshot.agent_branch(agent);
        let branch = branch
            .unwrap_or_else(|| ThreadHistory::from_entries(self.session_id.clone(), Vec::new()));
        // The spawn commits before the child's first prompt. That gap is
        // unfinished work too, not an idle turn with nothing to continue.
        let unfinished_run = matches!(agent, AgentId::Sub(_))
            && branch.agent_messages().is_empty()
            && !branch
                .entries()
                .iter()
                .any(|entry| matches!(entry.entry, LogEntryKind::SubAgentEnd { .. }));
        if unfinished_run
            || crate::repair::turn_unanswered(&branch)
            || !crate::repair::unanswered_tool_calls(&branch).is_empty()
        {
            return Ok(crate::TurnState::Interrupted);
        }
        let session = self.session_id.as_str();
        let store = writer.writable()?;
        store.set_turn(session, thread_id, crate::TurnState::Idle)?;
        Ok(crate::TurnState::Idle)
    }

    /// Read the turn state an earlier process stored for sub-agent
    /// `agent_id` on its run of the selected branch, for a caller that
    /// picks the run up and is not running the turn. It is read as the
    /// main agent's is when a log comes to be on its thread: a turn
    /// left working reads as interrupted or is stored idle. From then on
    /// [`Self::turn`] answers with it. Idle where the branch shows no
    /// run of that sub-agent.
    pub fn pick_up_turn(&mut self, agent_id: usize) -> Result<crate::TurnState, SessionError> {
        let agent = AgentId::Sub(agent_id);
        if !self.owns_sub_agent(agent_id) {
            return Ok(crate::TurnState::Idle);
        }
        let read = self.branch_read(agent);
        let writer = self.store.lock().expect("SQLite mutex poisoned");
        let thread = writer.held().thread(agent);
        let (Some(thread_id), Some(store)) = (thread, writer.store.as_ref()) else {
            return Ok(crate::TurnState::Idle);
        };
        let stored = store.turn(&self.session_id, thread_id)?;
        let turn = self.settle_turn(&writer, read, agent, (stored, thread_id))?;
        writer.held().turns.insert(thread_id, turn);
        Ok(turn)
    }

    /// Look up the named entry on the source path before resolving a
    /// "before" gesture. Its parent alone could be shared by two siblings.
    pub fn find_on_path(&self, id: &EntryId) -> Result<Option<Found>, SessionError> {
        let Some(found) = self.find(id)? else {
            return Ok(None);
        };
        if let Some((thread, seq)) = found.at
            && !self.threads.path(self.head_at()).holds(thread, seq)
        {
            return Ok(None);
        }
        Ok(Some(found))
    }

    /// Validate a fork point without creating a branch or
    /// requiring a writable log. Preview and mutation share the same rules
    /// for which entries can anchor the main thread.
    pub fn validate_head(&self, id: &EntryId) -> Result<(), SessionError> {
        self.validated_head(id).map(|_| ())
    }

    /// [`Self::validate_head`], returning where the entry was found.
    fn validated_head(&self, id: &EntryId) -> Result<Found, SessionError> {
        let found = self.find(id)?.ok_or_else(|| {
            SessionError::InvalidHead(format!("entry {id} is not in this session's log"))
        })?;
        if !found.can_be_head {
            return Err(SessionError::InvalidHead(format!(
                "entry {id} is not a main-thread or system-prompt entry"
            )));
        }
        Ok(found)
    }

    /// The first persistence error that stopped this writer, if any.
    pub fn write_failure(&self) -> Option<PersistenceFailure> {
        self.writer().write_failure()
    }

    /// Subscribe a branch driver's one-shot failure sender before its first
    /// live event. Every driver is told when the shared writer fails. A
    /// construction-time failure is reported immediately.
    pub fn install_failure_signal(&mut self, signal: PersistenceFailureSender) {
        let mut writer = self.writer();
        match &writer.write_state {
            WriteState::WriteFailed(failure) => {
                let _ = signal.send(failure.clone());
            }
            _ => {
                writer
                    .failure_signals
                    .retain(|previous| !previous.is_closed());
                writer.failure_signals.push(signal);
            }
        }
    }

    /// The shared session database, not a per-session file. Use
    /// [`Self::storage_metadata`] for session size/time.
    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    /// The project the session is stored under.
    pub fn project_id(&self) -> &str {
        &self.project_id
    }

    /// Whether the store holds the session yet.
    ///
    /// A created log is stored with its first input (see the
    /// [module docs](self)). Until then its
    /// entries live only here and the store does not know the session id.
    /// A caller that would hand the session back to the store, rather than
    /// keep it in memory, has to ask: there would be nothing to hand.
    pub fn is_durable(&self) -> bool {
        self.store.lock().expect("SQLite mutex poisoned").stored
    }

    /// The id under which this log is listed by `aj list-sessions`.
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// The last entry of `agent`'s thread, or `None` if it has none. For
    /// the main agent that is the most recently appended main entry of
    /// the session, on any branch or on the draft the main agent is on.
    /// For a sub-agent, the last entry of an owned run. An inherited
    /// transcript can be inspected through [`Self::branch`] but not extended.
    pub fn latest_leaf(&self, agent: AgentId) -> Option<EntryId> {
        if agent == AgentId::Main {
            let drafted = self.draft.iter().flat_map(|draft| draft.entries.iter());
            let mut drafted = drafted.rev();
            if let Some(last) = drafted.find(|entry| entry.thread == ThreadKind::Main) {
                return Some(last.id.clone());
            }
        }
        let first_is_main = self.first.as_ref().is_none_or(|first| first.main);
        if let AgentId::Sub(n) = agent {
            let index = *self.runs().get(&n)?;
            return Some(self.threads.get(index)?.tip_id.clone());
        }
        self.threads
            .leaf(agent, self.head_at(), first_is_main)
            .cloned()
    }

    /// The entry the main agent is at: the one its next entry follows.
    /// `None` only while the session has no main-thread entry. See the
    /// `head` field for the full contract.
    pub fn head(&self) -> Option<&EntryId> {
        self.head.as_ref()
    }

    /// How many entries the session has: the stored ones and those of
    /// the draft the main agent is on.
    pub fn len(&self) -> usize {
        let drafted = self.draft.as_ref().map_or(0, |draft| draft.entries.len());
        usize::try_from(self.count).expect("log length fits usize") + drafted
    }

    /// Position of the last entry the store holds, `0` when it holds
    /// none. This is the high-water mark of the 1-based positions
    /// [`Self::append`] hands out (see [`EntryRef`]). A draft's entries
    /// have none.
    pub fn last_seq(&self) -> u64 {
        self.count
    }

    /// Whether the session has no entry, stored or drafted.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The highest number already visible in this conversation. Siblings
    /// allocate independently but never shadow an inherited agent.
    pub fn max_agent_id(&self) -> Option<usize> {
        self.threads
            .runs(&self.threads.path(self.head_at()))
            .into_keys()
            .max()
    }

    /// Every sub-agent in the stored session, including sibling histories.
    pub fn sub_agent_ids(&self) -> BTreeSet<usize> {
        self.threads
            .iter()
            .filter_map(|thread| match thread.owner {
                AgentId::Sub(n) => Some(n),
                AgentId::Main => None,
            })
            .collect()
    }

    /// The id of the system-prompt entry, if the session has one. It is
    /// written as the parent of the first main-thread entry.
    pub fn system_prompt_id(&self) -> Option<&EntryId> {
        if self.count == 0 {
            let first = self.draft.as_ref()?.entries.first()?;
            return matches!(first.entry, LogEntryKind::SystemPrompt { .. }).then_some(&first.id);
        }
        let first = self.first.as_ref()?;
        first.system_prompt.then_some(&first.id)
    }

    /// Record the assembled system prompt as the root [ThreadKind::Meta]
    /// entry of this log. May only be called on an empty log; once the
    /// session has any other entries the system prompt is fixed for its
    /// lifetime. Returns the id of the new entry.
    ///
    /// The system prompt waits in the session's draft (see
    /// [`LogEntryKind::is_work`]): it is stored with the session's
    /// first input.
    pub fn set_system_prompt(&mut self, text: String) -> Result<EntryRef, SessionError> {
        self.ensure_writable()?;
        if !self.is_empty() {
            return Err(SessionError::InvalidAppend(
                "system prompt can only be set on an empty log".to_string(),
            ));
        }
        self.append(AgentId::Main, LogEntryKind::SystemPrompt { text })
    }

    /// Record a compaction checkpoint on `agent`'s thread, anchored at
    /// the thread's current leaf. `first_kept_entry_id`
    /// must be an existing entry in the log. Retained users must be distinct
    /// original user messages on this thread's ancestry before that cut.
    #[allow(clippy::too_many_arguments)]
    pub fn append_compaction(
        &mut self,
        agent: AgentId,
        summary: String,
        first_kept_entry_id: EntryId,
        retained_user_entry_ids: Vec<EntryId>,
        tokens_before: u64,
        tokens_after: Option<u64>,
        details: Option<crate::compaction::CompactionDetails>,
        usage: aj_models::types::Usage,
    ) -> Result<EntryRef, SessionError> {
        self.append_compaction_to(
            None,
            agent,
            summary,
            first_kept_entry_id,
            retained_user_entry_ids,
            tokens_before,
            tokens_after,
            details,
            usage,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn append_compaction_to(
        &mut self,
        branch: Option<ThreadId>,
        agent: AgentId,
        summary: String,
        first_kept_entry_id: EntryId,
        retained_user_entry_ids: Vec<EntryId>,
        tokens_before: u64,
        tokens_after: Option<u64>,
        details: Option<crate::compaction::CompactionDetails>,
        usage: aj_models::types::Usage,
    ) -> Result<EntryRef, SessionError> {
        self.ensure_writable()?;
        let Some(cut) = self.find(&first_kept_entry_id)? else {
            return Err(SessionError::InvalidAppend(format!(
                "compaction first_kept_entry_id {first_kept_entry_id} not found in log"
            )));
        };
        let child = match agent {
            AgentId::Sub(_) => Some(match branch {
                Some(id) => self.read_bound(id, agent)?.read()?,
                None => self.branch(agent)?,
            }),
            AgentId::Main => None,
        };
        let inherited = child
            .as_ref()
            .and_then(|read| read.agent_branch(agent))
            .is_some_and(|branch| {
                branch.entries().iter().any(|entry| {
                    matches!(
                        entry.entry,
                        LogEntryKind::SubAgentSpawn {
                            inherit_context: true,
                            ..
                        }
                    )
                })
            });
        if let Some(read) = &child
            && !read.model_branch(agent).is_some_and(|branch| {
                branch
                    .entries()
                    .iter()
                    .any(|entry| entry.id == first_kept_entry_id)
            })
        {
            return Err(SessionError::InvalidAppend(
                "child compaction cut must belong to its own context or frozen parent context"
                    .into(),
            ));
        }
        if !retained_user_entry_ids.is_empty() {
            // Each is looked up in the store's index. No entry is read.
            let head = match branch {
                Some(id) => {
                    let index = self.branch_index(id)?;
                    Some((index, self.threads.get(index).expect("branch").tip))
                }
                None => self.head_at(),
            };
            let end = match agent {
                AgentId::Main => head,
                AgentId::Sub(n) => self.threads.run_of(head, n).and_then(|run| {
                    let thread = self.threads.get(run)?;
                    Some((run, thread.tip))
                }),
            };
            let ancestry = self.threads.ancestry(end);
            // Where an entry sits among `agent`'s entries on the branch.
            // A draft's follow the stored ones.
            let place = |id: &EntryId, found: &Found| match found.at {
                _ if found.meta => None,
                Some((thread, seq)) => {
                    let owned = self.threads.get(thread).map(|thread| thread.owner) == Some(agent)
                        || (matches!(agent, AgentId::Sub(_)) && inherited);
                    (owned && on_branch(&ancestry, thread, seq)).then_some(seq)
                }
                None if agent == AgentId::Main => {
                    Some(self.count + 1).filter(|_| self.drafted(id).is_some())
                }
                None => None,
            };
            let distinct: BTreeSet<_> = retained_user_entry_ids.iter().collect();
            let mut valid = distinct.len() == retained_user_entry_ids.len();
            let cut = place(&first_kept_entry_id, &cut);
            valid &= cut.is_some();
            for id in &retained_user_entry_ids {
                let found = self.find(id)?;
                let before = found.as_ref().is_some_and(|found| {
                    found.user_message
                        && place(id, found).zip(cut).is_some_and(|(at, cut)| at < cut)
                });
                valid &= before;
            }
            if !valid {
                return Err(SessionError::InvalidAppend(
                    "retained compaction users must be distinct user messages before the cut on this ancestry".into(),
                ));
            }
        }
        self.put_chain(
            branch,
            Some(agent),
            None,
            LogEntryKind::Compaction {
                summary,
                first_kept_entry_id,
                retained_user_entry_ids,
                tokens_before,
                tokens_after,
                details,
                usage,
            },
            None,
            None,
        )
    }

    /// Start a run of sub-agent `agent_id` with its
    /// [`LogEntryKind::SubAgentSpawn`] entry, at `parent_head` (the
    /// parent thread's head at spawn time, the assistant message
    /// carrying the spawning tool call). See [`Self::start_run`].
    pub fn append_subagent_spawn(
        &mut self,
        agent_id: usize,
        parent_head: EntryId,
        task: &str,
        tool_name: &str,
        call_id: Option<&str>,
        background: bool,
        settings: &AgentSettings,
        inherit_context: bool,
    ) -> Result<EntryRef, SessionError> {
        let mut settings = settings.clone();
        // Thinking display is session-live state. It follows the creator on
        // creation and reseeds from config on resume, so it must not become
        // part of a persisted sub-agent snapshot either.
        settings.thinking_display.clear();
        self.start_run(
            agent_id,
            parent_head,
            LogEntryKind::SubAgentSpawn {
                inherit_context,
                task: task.to_string(),
                tool_name: tool_name.to_string(),
                call_id: call_id.map(str::to_owned),
                background,
                settings,
            },
        )
    }

    /// Record that sub-agent `agent_id`'s run on the selected branch ended
    /// with `response`, its final response: the response and the end
    /// record it reports through go to the end of the run's thread in one
    /// commit, with `notification` waiting as for
    /// [`Self::append_subagent_end`]. Returns the end record.
    ///
    /// Refused as [`SessionError::InvalidAppend`], with nothing stored,
    /// for a response that does not end a turn and for a run that ended.
    pub fn append_subagent_report(
        &mut self,
        agent_id: usize,
        response: &AgentMessage,
        notification: Option<&AgentMessage>,
    ) -> Result<EntryRef, SessionError> {
        use aj_models::types::Message;
        let invalid = |why: String| SessionError::InvalidAppend(why);
        if !matches!(response.as_stored_wire(), Some(Message::Assistant(it)) if it.ends_turn()) {
            return Err(invalid(
                "a run reports with a response that ends its turn".into(),
            ));
        }
        let outcome = aj_agent::sub_agent_outcome(std::slice::from_ref(response))
            .map_err(|error| invalid(error.to_string()))?;
        let message = LogEntryKind::Message {
            message: response.clone(),
        };
        let end = LogEntryKind::SubAgentEnd {
            conclusion: outcome.conclusion,
            report: outcome.text,
        };
        let agent = Some(AgentId::Sub(agent_id));
        self.put_chain(None, agent, None, message, Some(end), notification)
    }

    /// Record how sub-agent `agent_id`'s run on the selected branch ended,
    /// at the end of its thread, with `notification` waiting for its originating
    /// Main thread in the same commit, not the selected branch. `None` when
    /// the branch shows no such run.
    ///
    /// A run has one end record. A second one is refused as
    /// [`SessionError::InvalidAppend`] by the transaction that would have
    /// appended it, and stores nothing.
    pub fn append_subagent_end(
        &mut self,
        agent_id: usize,
        conclusion: aj_agent::events::SubAgentConclusion,
        report: &str,
        notification: Option<&AgentMessage>,
    ) -> Result<Option<EntryRef>, SessionError> {
        if self.latest_leaf(AgentId::Sub(agent_id)).is_none() {
            return Ok(None);
        }
        let end = LogEntryKind::SubAgentEnd {
            conclusion,
            report: report.to_owned(),
        };
        self.put(Some(AgentId::Sub(agent_id)), None, end, notification)
            .map(Some)
    }
}

/// Note the turn state the store left a thread in when it appended an
/// entry there, for a sub-agent's run or the thread the main agent is on.
/// An interrupted turn stays so while it is only stored as working:
/// an open answers its tool calls without running it, and
/// [`SessionLog::start_turn`] is what takes it up.
fn note_turn(shared: &mut Held, thread: ThreadId, _sub: bool, turn: Option<crate::TurnState>) {
    let Some(turn) = turn else {
        return;
    };
    let known = shared.turns.entry(thread).or_default();
    if (*known, turn) != (crate::TurnState::Interrupted, crate::TurnState::Working) {
        *known = turn;
    }
}

/// Access to one branch under the session's log lock. A writable access is
/// lent only inside a journal's recorded operation. A read access cannot
/// append entries or change thread state.
pub struct ThreadAccess<L> {
    pub(crate) log: L,
    pub(crate) id: Option<ThreadId>,
}

/// The writable facade lent by a journal's recorded operation.
pub type ThreadLog<'a> = ThreadAccess<&'a mut SessionLog>;
/// A branch read while its session's shared log lock is held.
pub type ThreadReadLog<'a> = ThreadAccess<&'a SessionLog>;

impl Held {
    pub(crate) fn bound_owner(
        &self,
        branch: ThreadId,
        agent: AgentId,
    ) -> Result<(AgentId, ThreadId), SqliteError> {
        let thread = match agent {
            AgentId::Main => self.owned_runs.contains_key(&branch).then_some(branch),
            AgentId::Sub(n) => self
                .owned_runs
                .get(&branch)
                .and_then(|runs| runs.get(&n))
                .copied(),
        };
        thread
            .map(|thread| (agent, thread))
            .ok_or_else(|| SqliteError::NoThread(format!("{agent:?} on branch {branch}")))
    }

    pub(crate) fn bound_waiting(
        &self,
        branch: ThreadId,
        agent: AgentId,
    ) -> aj_agent::queue::WaitingList {
        self.bound_owner(branch, agent)
            .ok()
            .and_then(|(_, thread)| self.waiting.get(&thread))
            .cloned()
            .unwrap_or_default()
    }

    pub(crate) fn bound_turn(&self, branch: ThreadId, agent: AgentId) -> crate::TurnState {
        self.bound_owner(branch, agent)
            .ok()
            .and_then(|(_, thread)| self.turns.get(&thread))
            .copied()
            .unwrap_or_default()
    }

    pub(crate) fn bound_agents(&self, branch: ThreadId) -> Vec<AgentId> {
        let mut subs: Vec<_> = self
            .owned_runs
            .get(&branch)
            .into_iter()
            .flat_map(|runs| runs.keys().copied())
            .collect();
        subs.sort_unstable();
        std::iter::once(AgentId::Main)
            .chain(subs.into_iter().map(AgentId::Sub))
            .collect()
    }
}

impl SessionLog {
    pub(crate) fn runtime_binding(&self) -> Arc<std::sync::OnceLock<ThreadId>> {
        match &self.draft {
            Some(draft) => Arc::clone(&draft.binding),
            None => Arc::new(std::sync::OnceLock::from(
                self.current_branch_id().expect("a stored branch"),
            )),
        }
    }
    pub(crate) fn owns_draft_binding(&self, binding: &Arc<std::sync::OnceLock<ThreadId>>) -> bool {
        self.draft
            .as_ref()
            .is_some_and(|draft| Arc::ptr_eq(&draft.binding, binding))
    }
    pub(crate) fn bound_head(&self, id: Option<ThreadId>) -> Option<&EntryId> {
        match id {
            Some(id) => {
                let thread = self.threads.get(self.threads.branch(id)?)?;
                (!thread.tip_id.is_empty()).then_some(&thread.tip_id)
            }
            None => self.head(),
        }
    }
    pub fn current_branch_id(&self) -> Option<ThreadId> {
        self.held().main
    }
    pub fn branch_ids(&self) -> Vec<ThreadId> {
        self.threads
            .iter()
            .filter(|thread| thread.is_branch())
            .filter_map(|thread| thread.id)
            .collect()
    }

    fn branch_index(&self, id: ThreadId) -> Result<usize, SessionError> {
        self.threads
            .branch(id)
            .ok_or_else(|| SessionError::InvalidHead(format!("unknown main branch {id}")))
    }

    fn branch_tip(&self, id: ThreadId) -> Option<EntryId> {
        let thread = self.threads.get(self.threads.branch(id)?)?;
        (!thread.tip_id.is_empty())
            .then(|| thread.tip_id.clone())
            .or_else(|| self.system_prompt_id().cloned())
    }

    fn note_bound_runs(&self, writer: &StoreHandle, branch: ThreadId) -> Result<(), SqliteError> {
        let index = self
            .threads
            .branch(branch)
            .ok_or_else(|| SqliteError::NoThread(format!("branch {branch}")))?;
        let runs = self
            .threads
            .owned_runs(Some(index))
            .into_iter()
            .filter_map(|(n, index)| Some((n, self.threads.get(index)?.id?)))
            .collect();
        writer.held().owned_runs.insert(branch, runs);
        Ok(())
    }

    /// Bind to an existing main thread. Recovery is performed once per
    /// thread per host, never when another client opens the same branch.
    pub fn bind_branch(&mut self, id: ThreadId) -> Result<ThreadLog<'_>, SessionError> {
        self.branch_index(id)?;
        let writer = self.store.lock().expect("SQLite mutex poisoned");
        if !writer.held().owned_runs.contains_key(&id) {
            if self.foreign
                && writer
                    .writable()?
                    .thread_directory(&self.session_id, id)?
                    .is_none()
            {
                return Err(Self::missing_directory(id));
            }
            let read = self.read_bound(id, AgentId::Main)?;
            let stored = writer.writable()?.turn(&self.session_id, id)?;
            let turn = if writer.held().main == Some(id) {
                writer.held().turn_of(AgentId::Main)
            } else {
                self.settle_turn(&writer, read, AgentId::Main, (stored, id))?
            };
            self.note_bound_runs(&writer, id)?;
            writer.held().turns.insert(id, turn);
        }
        drop(writer);
        Ok(ThreadAccess {
            log: self,
            id: Some(id),
        })
    }

    fn read_bound(&self, id: ThreadId, agent: AgentId) -> Result<ThreadRead, SessionError> {
        let index = self.branch_index(id)?;
        let thread = self.threads.get(index).expect("validated branch");
        let head = self.branch_tip(id);
        let mut read = ThreadRead {
            timeline: self.timeline.clone(),
            database: self.path.clone(),
            project_id: self.project_id.clone(),
            session_id: self.session_id.clone(),
            plan: head
                .as_ref()
                .map(|head| self.plan(head, (index, thread.tip))),
            stored: true,
            count: self.count,
            scope: Scope::Context {
                users: false,
                runs: true,
            },
            head,
            draft: None,
        };
        if let AgentId::Sub(n) = agent {
            read.scope = Scope::Runs {
                agent: n,
                users: false,
            };
        }
        Ok(read)
    }

    /// Create a new branch and its first durable action in one commit.
    /// Even a fork at a thread's tip creates a distinct owner.
    pub fn fork_branch(
        &mut self,
        at: &EntryId,
        entries: Vec<LogEntryKind>,
        input: Option<aj_agent::queue::Waiting>,
    ) -> Result<ThreadId, SessionError> {
        self.ensure_writable()?;
        if entries.is_empty() && input.is_none() {
            return Err(SessionError::InvalidAppend(
                "a fork needs a durable action".into(),
            ));
        }
        let found = self.validated_head(at)?;
        let (parent, seq) = found.at.ok_or_else(|| {
            SessionError::InvalidHead("a fork must continue a committed entry".into())
        })?;
        let parent_id = self
            .threads
            .get(parent)
            .and_then(|thread| thread.id)
            .expect("stored parent");
        let mut previous = at.clone();
        let mut prepared = Vec::new();
        for mut kind in entries {
            if matches!(
                kind,
                LogEntryKind::SystemPrompt { .. }
                    | LogEntryKind::Context { .. }
                    | LogEntryKind::SubAgentSpawn { .. }
                    | LogEntryKind::SubAgentEnd { .. }
            ) {
                return Err(SessionError::InvalidAppend(
                    "a fork's entries must belong to its main thread".into(),
                ));
            }
            if let LogEntryKind::EnvChange { env } = &kind {
                validate_session_env(env)
                    .map_err(|error| SessionError::InvalidAppend(error.to_string()))?;
            }
            if let LogEntryKind::Message { message } = &mut kind {
                compact_message(message);
            }
            let id = match &kind {
                LogEntryKind::Message { message } if !message.id().is_empty() => {
                    message.id().to_owned()
                }
                _ => self.mint_id(),
            };
            let entry = Arc::new(LogEntry {
                id: id.clone(),
                parent_id: Some(previous),
                timestamp: Some(Utc::now()),
                thread: ThreadKind::Main,
                agent_id: None,
                entry: kind,
            });
            previous = id;
            prepared.push(entry);
        }
        let source = self
            .current_branch_id()
            .ok_or_else(|| SessionError::InvalidHead("a fork needs a stored source".into()))?;
        let shared = Arc::clone(&self.store);
        let writer = shared.lock().expect("SQLite mutex poisoned");
        #[cfg(any(test, feature = "test-support"))]
        if self.sqlite_commit_fault {
            writer.writable()?.refuse_entry_writes();
        }
        if self.foreign
            && writer
                .writable()?
                .thread_directory(&self.session_id, parent_id)?
                .is_none()
        {
            return Err(Self::missing_directory(parent_id));
        }
        let mut write = writer.writable()?.begin(&self.session_id, Utc::now())?;
        write.require_source(source)?;
        let id = write.fork(parent_id, seq)?;
        let refs: Vec<_> = prepared.iter().map(Arc::as_ref).collect();
        let landed = write.append(id, &refs).map_err(|error| match error {
            SqliteError::EntryExists { .. } => SessionError::InvalidAppend(error.to_string()),
            other => other.into(),
        })?;
        if let Some(item) = &input {
            write.save_pending((AgentId::Main, id), &crate::pending::row(item)?)?;
        }
        self.committed_at = Some(write.commit()?.updated_at);
        let index = self
            .threads
            .start(AgentId::Main, Some(id), Some((parent, seq)), at.clone());
        {
            let mut held = writer.held();
            held.owned_runs.insert(id, HashMap::new());
            held.turns.insert(id, crate::TurnState::Idle);
            if let Some(item) = input {
                held.hold(id, item);
            }
            for committed in &landed {
                note_turn(&mut held, id, false, committed.turn);
            }
        }
        for (entry, landed) in prepared.into_iter().zip(landed) {
            self.land(index, &entry, landed.seq);
            self.committed.push((landed.seq, index, entry));
        }
        Ok(id)
    }
}

impl<L: std::ops::Deref<Target = SessionLog>> ThreadAccess<L> {
    /// The entries of a committed batch visible on this branch. Filtering
    /// uses the shared thread index, never a transcript read.
    pub fn visible_entries(&self, entries: &Entries) -> Entries {
        let head = self
            .id
            .and_then(|id| {
                let index = self.log.threads.thread_of(id)?;
                Some((index, self.log.threads.get(index)?.tip))
            })
            .or_else(|| {
                if self.id.is_none() {
                    self.log.head_at()
                } else {
                    None
                }
            });
        let path = self.log.threads.path(head);
        let kept = entries
            .entries
            .iter()
            .filter_map(|entry| {
                let index = self.log.threads.thread_of(entry.thread)?;
                (entry.entry.thread == ThreadKind::Meta || path.holds(index, entry.seq))
                    .then(|| (entry.seq, index, Arc::clone(&entry.entry)))
            })
            .collect();
        entries_of(&self.log.threads, kept)
    }
    pub fn is_durable(&self) -> bool {
        self.log.is_durable()
    }
    pub fn is_draft(&self) -> bool {
        self.id.is_none()
    }
    pub fn is_empty(&self) -> bool {
        self.log.is_empty()
    }
    pub fn len(&self) -> usize {
        self.log.len()
    }
    pub fn max_agent_id(&self) -> Option<usize> {
        let Some(id) = self.id else {
            return self.log.max_agent_id();
        };
        let index = self.log.threads.branch(id)?;
        let head = (index, self.log.threads.get(index)?.tip);
        self.log
            .threads
            .runs(&self.log.threads.path(Some(head)))
            .into_keys()
            .max()
    }
    pub fn storage_metadata(&self) -> Result<Option<crate::SessionMetadata>, SessionError> {
        self.log.storage_metadata()
    }
    pub fn branch_read_at(&self, entry: &EntryId) -> Result<Option<ThreadRead>, SessionError> {
        self.log.branch_read_at(entry)
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn all(&self) -> LogSnapshot {
        self.whole().read().expect("read the whole session")
    }
    pub fn read(&self, read: ThreadRead) -> Result<LogSnapshot, SessionError> {
        self.log.read(read)
    }
    pub fn id(&self) -> Option<ThreadId> {
        self.id.or_else(|| self.log.current_branch_id())
    }
    pub fn session_id(&self) -> &str {
        self.log.session_id()
    }
    pub fn head(&self) -> Option<&EntryId> {
        if self.id.is_none() {
            return self.log.head();
        }
        let index = self
            .log
            .threads
            .thread_of(self.id.expect("stored branch"))?;
        let thread = self.log.threads.get(index)?;
        (!thread.tip_id.is_empty()).then_some(&thread.tip_id)
    }
    pub fn last_seq(&self) -> u64 {
        self.log.last_seq()
    }
    pub fn branch_read(&self, agent: AgentId) -> ThreadRead {
        if self.id.is_none() {
            return self.log.branch_read(agent);
        }
        self.log
            .read_bound(self.id.expect("stored branch"), agent)
            .expect("bound branch remains present")
    }
    pub fn client_read(&self) -> ThreadRead {
        self.branch_read(AgentId::Main).for_client()
    }
    pub fn state(&self) -> Result<LogSnapshot, SessionError> {
        self.log.read(self.branch_read(AgentId::Main).state_only())
    }
    pub fn branch(&self, agent: AgentId) -> Result<LogSnapshot, SessionError> {
        self.log.read(self.branch_read(agent))
    }
    pub fn find(&self, id: &EntryId) -> Result<Option<Found>, SessionError> {
        self.log.find(id)
    }
    pub fn system_prompt(&self) -> Result<Option<String>, SessionError> {
        self.log.system_prompt()
    }
    pub fn whole(&self) -> ThreadRead {
        self.branch_read(AgentId::Main).whole()
    }
    pub fn latest_leaf(&self, agent: AgentId) -> Option<EntryId> {
        if self.id.is_none() {
            return self.log.latest_leaf(agent);
        }
        let (_, thread) = self
            .log
            .held()
            .bound_owner(self.id.expect("stored branch"), agent)
            .ok()?;
        let index = self.log.threads.thread_of(thread)?;
        Some(self.log.threads.get(index)?.tip_id.clone())
    }
    pub fn owns_sub_agent(&self, n: usize) -> bool {
        if self.id.is_none() {
            return self.log.owns_sub_agent(n);
        }
        self.log
            .held()
            .bound_owner(self.id.expect("stored branch"), AgentId::Sub(n))
            .is_ok()
    }
    pub fn waiting(&self, agent: AgentId) -> aj_agent::queue::WaitingList {
        if self.id.is_none() {
            return self.log.waiting(agent);
        }
        self.log
            .held()
            .bound_waiting(self.id.expect("stored branch"), agent)
    }
    pub fn next_waiting(
        &self,
        agent: AgentId,
        kind: aj_agent::queue::WaitingKind,
    ) -> Option<AgentMessage> {
        self.waiting(agent)
            .next(kind)
            .cloned()
            .map(|item| item.into_message())
    }
    pub fn turn(&self, agent: AgentId) -> crate::TurnState {
        if self.id.is_none() {
            return self.log.turn(agent);
        }
        self.log
            .held()
            .bound_turn(self.id.expect("stored branch"), agent)
    }

    pub fn restore_tasks(&self, agent: AgentId) -> Result<Vec<crate::TaskRecord>, SessionError> {
        if self.id.is_none() {
            return self.log.restore_tasks(agent);
        }
        let thread = self
            .log
            .held()
            .bound_owner(self.id.expect("stored branch"), agent)?
            .1;
        self.log.writer().tasks_of(agent, thread)
    }
    pub fn last_task_id(&self) -> Result<usize, SessionError> {
        self.log.writer().last_task_id_for(self.id)
    }
    pub fn goal_usage(&self) -> Result<GoalUsage, SessionError> {
        let read = self.branch_read(AgentId::Main);
        let writer = self.log.writer();
        match read.plan {
            Some(plan) => Ok(plan.goal_usage(writer.writable()?)?),
            None => Ok(GoalUsage::default()),
        }
    }
    pub fn sub_agents_with_work(&self) -> Result<Vec<LeftSubAgent>, SessionError> {
        if self.id.is_none() {
            return self.log.sub_agents_with_work();
        }
        let writer = self.log.writer();
        let owned = writer
            .held()
            .owned_runs
            .get(&self.id.expect("stored branch"))
            .cloned()
            .unwrap_or_default();
        let mut found = Vec::new();
        for (thread, working) in writer
            .writable()?
            .sub_threads_with_work(&self.log.session_id)?
        {
            if let Some((&agent_id, _)) = owned.iter().find(|(_, id)| **id == thread) {
                found.push(LeftSubAgent { agent_id, working });
            }
        }
        found.sort_by_key(|run| run.agent_id);
        Ok(found)
    }
}

impl<L: std::ops::DerefMut<Target = SessionLog>> ThreadAccess<L> {
    pub fn finish_task(
        &self,
        id: usize,
        owner: AgentId,
        notification: &AgentMessage,
    ) -> Result<(), SessionError> {
        if self.id.is_none() {
            return self.log.finish_task(id, owner, notification);
        }
        let writer = self.log.writer();
        let owner = writer
            .held()
            .bound_owner(self.id.expect("stored branch"), owner)?;
        writer.finish_task_for(id, Some(owner), notification)
    }

    pub fn save_task_notification(
        &self,
        owner: AgentId,
        notification: &AgentMessage,
    ) -> Result<(), SessionError> {
        if self.id.is_none() {
            return self.log.save_task_notification(owner, notification);
        }
        let writer = self.log.writer();
        let owner = writer
            .held()
            .bound_owner(self.id.expect("stored branch"), owner)?;
        writer.save_pending_for(
            owner,
            aj_agent::queue::Waiting::TaskNotification(notification.clone()),
        )
    }

    pub fn set_turn(&self, agent: AgentId, turn: crate::TurnState) -> Result<(), SessionError> {
        if self.id.is_none() {
            return self.log.set_turn(agent, turn);
        }
        let writer = self.log.writer();
        let owner = writer
            .held()
            .bound_owner(self.id.expect("stored branch"), agent)?;
        writer.set_turn_for(owner.1, turn)
    }

    pub fn set_session_archived(&mut self, archived: bool) -> Result<(), SessionError> {
        self.log.set_archived(archived)
    }
    pub fn append(
        &mut self,
        agent: AgentId,
        entry: LogEntryKind,
    ) -> Result<EntryRef, SessionError> {
        if self.id.is_none() {
            return self.log.append(agent, entry);
        }
        self.log.put_chain(
            Some(self.id.expect("stored branch")),
            Some(agent),
            None,
            entry,
            None,
            None,
        )
    }
    pub fn edit_input(
        &mut self,
        agent: AgentId,
        edit: aj_agent::queue::QueueEdit<'_>,
    ) -> Result<Option<String>, SessionError> {
        if self.id.is_none() {
            return self.log.edit_input(agent, edit);
        }
        let before = self.waiting(agent).input();
        let id = before.as_ref().map(|(_, input)| input.id.clone());
        let (after, taken) = edit.apply(before.clone());
        match (after, id) {
            (after, _) if after == before => {}
            (Some((kind, input)), _) => {
                let writer = self.log.writer();
                let owner = writer
                    .held()
                    .bound_owner(self.id.expect("stored branch"), agent)?;
                writer.save_pending_for(owner, aj_agent::queue::Waiting::Input(kind, input))?;
            }
            (None, Some(id)) => {
                let writer = self.log.writer();
                let thread = writer
                    .held()
                    .bound_owner(self.id.expect("stored thread"), agent)?
                    .1;
                writer.forget_pending(thread, &id)?
            }
            _ => {}
        }
        Ok(taken)
    }
    pub fn start_turn(&mut self, agent: AgentId) {
        if self.id.is_none() {
            return self.log.start_turn(agent);
        }
        let writer = self.log.writer();
        let mut held = writer.held();
        if let Ok((_, thread)) = held.bound_owner(self.id.expect("stored branch"), agent) {
            let turn = held.turns.entry(thread).or_default();
            if *turn == crate::TurnState::Interrupted {
                *turn = crate::TurnState::Working;
            }
        }
    }
    #[allow(clippy::too_many_arguments)]
    pub fn append_compaction(
        &mut self,
        agent: AgentId,
        summary: String,
        first_kept_entry_id: EntryId,
        retained_user_entry_ids: Vec<EntryId>,
        tokens_before: u64,
        tokens_after: Option<u64>,
        details: Option<crate::compaction::CompactionDetails>,
        usage: aj_models::types::Usage,
    ) -> Result<EntryRef, SessionError> {
        if self.id.is_none() {
            return self.log.append_compaction(
                agent,
                summary,
                first_kept_entry_id,
                retained_user_entry_ids,
                tokens_before,
                tokens_after,
                details,
                usage,
            );
        }
        self.log.append_compaction_to(
            Some(self.id.expect("stored branch")),
            agent,
            summary,
            first_kept_entry_id,
            retained_user_entry_ids,
            tokens_before,
            tokens_after,
            details,
            usage,
        )
    }
    /// Name this stored thread, or hold original Main's draft name until its
    /// first durable action. Fork drafts remain unnamed.
    pub fn set_tag(&mut self, tag: Option<&str>) -> Result<(), SessionError> {
        if self.id.is_none() && !self.log.is_durable() {
            return self.log.set_tag(tag);
        }
        let id = self.id.ok_or_else(|| {
            SessionError::InvalidAppend("a branch must exist before naming it".into())
        })?;
        let writer = self.log.writer();
        Ok(writer
            .writable()?
            .set_branch_tag(&self.log.session_id, id, tag)?)
    }
    pub fn set_archived(&mut self, archived: bool) -> Result<(), SessionError> {
        if self.id.is_none() {
            return self.log.set_archived(archived);
        }
        let writer = self.log.writer();
        Ok(writer.writable()?.set_branch_archived(
            &self.log.session_id,
            self.id.expect("stored branch"),
            archived,
        )?)
    }
    pub fn pick_up_turn(&mut self, n: usize) -> Result<crate::TurnState, SessionError> {
        if self.id.is_none() {
            return self.log.pick_up_turn(n);
        }
        let agent = AgentId::Sub(n);
        let writer = self.log.writer();
        let thread = writer
            .held()
            .bound_owner(self.id.expect("stored branch"), agent)?
            .1;
        if let Some(turn) = writer.held().turns.get(&thread).copied() {
            return Ok(turn);
        }
        let stored = writer.writable()?.turn(&self.log.session_id, thread)?;
        let turn =
            self.log
                .settle_turn(&writer, self.branch_read(agent), agent, (stored, thread))?;
        writer.held().turns.insert(thread, turn);
        Ok(turn)
    }
    #[allow(clippy::too_many_arguments)]
    pub fn append_subagent_spawn(
        &mut self,
        agent_id: usize,
        parent_head: EntryId,
        task: &str,
        tool_name: &str,
        call_id: Option<&str>,
        background: bool,
        settings: &AgentSettings,
        inherit_context: bool,
    ) -> Result<EntryRef, SessionError> {
        if self.id.is_none() {
            return self.log.append_subagent_spawn(
                agent_id,
                parent_head,
                task,
                tool_name,
                call_id,
                background,
                settings,
                inherit_context,
            );
        }
        let parent = self
            .log
            .where_is(&parent_head)?
            .ok_or_else(|| SessionError::InvalidHead(parent_head.clone()))?;
        if self.log.threads.get(parent.0).and_then(|thread| thread.id)
            != Some(self.id.expect("stored branch"))
        {
            return Err(SessionError::InvalidAppend(
                "child must be spawned by its owning branch".into(),
            ));
        }
        let mut settings = settings.clone();
        settings.thinking_display.clear();
        self.log.put_chain(
            Some(self.id.expect("stored branch")),
            Some(AgentId::Sub(agent_id)),
            Some(parent_head),
            LogEntryKind::SubAgentSpawn {
                task: task.to_owned(),
                tool_name: tool_name.to_owned(),
                call_id: call_id.map(str::to_owned),
                background,
                settings,
                inherit_context,
            },
            None,
            None,
        )
    }
    pub fn append_subagent_report(
        &mut self,
        agent_id: usize,
        response: &AgentMessage,
        notification: Option<&AgentMessage>,
    ) -> Result<EntryRef, SessionError> {
        if self.id.is_none() {
            return self
                .log
                .append_subagent_report(agent_id, response, notification);
        }
        use aj_models::types::Message;
        if !matches!(response.as_stored_wire(), Some(Message::Assistant(it)) if it.ends_turn()) {
            return Err(SessionError::InvalidAppend(
                "a run reports with a response that ends its turn".into(),
            ));
        }
        let outcome = aj_agent::sub_agent_outcome(std::slice::from_ref(response))
            .map_err(|error| SessionError::InvalidAppend(error.to_string()))?;
        self.log.put_chain(
            Some(self.id.expect("stored branch")),
            Some(AgentId::Sub(agent_id)),
            None,
            LogEntryKind::Message {
                message: response.clone(),
            },
            Some(LogEntryKind::SubAgentEnd {
                conclusion: outcome.conclusion,
                report: outcome.text,
            }),
            notification,
        )
    }
    pub fn append_subagent_end(
        &mut self,
        agent_id: usize,
        conclusion: aj_agent::events::SubAgentConclusion,
        report: &str,
        notification: Option<&AgentMessage>,
    ) -> Result<Option<EntryRef>, SessionError> {
        if self.id.is_none() {
            return self
                .log
                .append_subagent_end(agent_id, conclusion, report, notification);
        }
        if !self.owns_sub_agent(agent_id) {
            return Ok(None);
        }
        self.log
            .put_chain(
                Some(self.id.expect("stored branch")),
                Some(AgentId::Sub(agent_id)),
                None,
                LogEntryKind::SubAgentEnd {
                    conclusion,
                    report: report.to_owned(),
                },
                None,
                notification,
            )
            .map(Some)
    }
}

/// Fixture construction and deterministic commit faults for persistence tests.
#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use super::*;

    #[cfg(test)]
    pub(crate) fn message_entry(message: AgentMessage) -> LogEntryKind {
        LogEntryKind::Message { message }
    }

    /// Make every later SQLite commit of this log fail inside its
    /// transaction, which then rolls back, as a full disk would.
    pub fn fail_sqlite_commits(log: &mut SessionLog) {
        log.sqlite_commit_fault = true;
    }

    /// A second connection that holds the write lock of the database
    /// `log` is stored in, as another process's bulk import does. The
    /// lock is released when the connection commits or drops.
    pub fn lock_database(log: &SessionLog) -> rusqlite::Connection {
        let other = rusqlite::Connection::open(log.path()).expect("open the database");
        other
            .execute_batch("BEGIN IMMEDIATE")
            .expect("take the lock");
        other
    }

    /// A session that `store` holds only as a legacy JSONL file, not yet
    /// imported: the entries `build` appends, one serialized entry per
    /// line, which is what the JSONL backend wrote. Returns its id and the
    /// file's path.
    pub fn jsonl_session(
        store: &crate::ProjectSessions,
        build: impl FnOnce(&mut SessionLog),
    ) -> (String, PathBuf) {
        // Built in a database of its own. Sharing the sessions directory
        // keeps the ids of two such sessions apart.
        let scratch = tempfile::tempdir().expect("scratch directory");
        let source = crate::ProjectSessions::for_project(
            scratch.path().join("sessions.sqlite3"),
            store.sessions_dir().to_owned(),
            "scratch".into(),
        );
        let mut log = SessionLog::create(&source).expect("create the source log");
        build(&mut log);
        let lines: String = log
            .all()
            .entries_in_order()
            .iter()
            .map(|entry| serde_json::to_string(entry).expect("serialize a record") + "\n")
            .collect();
        let path = crate::legacy::session_path(store, log.session_id());
        fs::write(&path, lines).expect("write the JSONL file");
        (log.session_id().to_owned(), path)
    }
}

#[cfg(test)]
mod tests {
    use crate::log::test_support::message_entry;
    use aj_agent::message::TaskNotification;
    use tempfile::TempDir;

    use super::*;
    use crate::persistence::ProjectSessions;
    use aj_models::types::{
        AssistantContent, AssistantMessage, TextContent, ToolCall, ToolResultMessage, UserContent,
        UserMessage,
    };
    use chrono::DateTime;
    /// A scratch directory for one test's persistence state, removed when the
    /// returned guard drops. Callers must hold the guard for as long as they
    /// use the directory.
    fn fresh_sessions_dir() -> TempDir {
        TempDir::new().expect("create temp dir")
    }

    fn env_map(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
        entries
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect()
    }

    fn say(log: &mut SessionLog, text: &str) -> Result<EntryRef, SessionError> {
        log.append(AgentId::Main, message_entry(user_text(text)))
    }

    fn user_text(text: &str) -> AgentMessage {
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

    fn assistant_tool_use(id: &str, name: &str) -> AgentMessage {
        AgentMessage::wire(Message::Assistant(AssistantMessage {
            content: vec![AssistantContent::ToolCall(ToolCall {
                is_raw: false,
                id: id.to_string(),
                name: name.to_string(),
                arguments: serde_json::json!({}),
            })],
            ..AssistantMessage::empty()
        }))
    }

    fn tool_result(id: &str, name: &str, body: &str) -> AgentMessage {
        AgentMessage::wire(Message::ToolResult(ToolResultMessage::text(
            id, name, body, false,
        )))
    }

    fn task_notification_msg(body: &str) -> AgentMessage {
        use aj_agent::message::{TaskNotification, TaskNotificationKind, TaskOutcome};
        AgentMessage::task_notification(TaskNotification::new(
            "cargo build".to_string(),
            TaskNotificationKind::Bash,
            TaskOutcome::Succeeded,
            body.to_string(),
        ))
    }

    fn detailed_text_tool_result(
        id: &str,
        name: &str,
        content: &str,
        summary: &str,
        body: &str,
    ) -> AgentMessage {
        let mut result = ToolResultMessage::text(id, name, content, false);
        result.details = Some(serde_json::json!({
            "kind": "text",
            "summary": summary,
            "body": body,
        }));
        AgentMessage::wire(Message::ToolResult(result))
    }

    fn agent_tool_result_details(message: &AgentMessage) -> &serde_json::Value {
        let Some(Message::ToolResult(result)) = message.as_stored_wire() else {
            panic!("expected tool-result agent message");
        };
        result.details.as_ref().expect("tool details")
    }

    fn wire_tool_result_details(message: &Message) -> &serde_json::Value {
        let Message::ToolResult(result) = message else {
            panic!("expected tool-result wire message");
        };
        result.details.as_ref().expect("tool details")
    }

    /// A second store under `dir` that holds `persistence`'s session `id`
    /// only as a JSONL file, not yet imported, and that file's path.
    fn as_jsonl(
        dir: &TempDir,
        persistence: &ProjectSessions,
        id: &str,
    ) -> (ProjectSessions, PathBuf) {
        let legacy = ProjectSessions::new(dir.path().join("legacy"));
        std::fs::create_dir_all(legacy.sessions_dir()).unwrap();
        let path = legacy.sessions_dir().join(format!("{id}.jsonl"));
        let text: String = persistence
            .read_entries(id)
            .unwrap()
            .iter()
            .map(|entry| serde_json::to_string(entry).unwrap() + "\n")
            .collect();
        std::fs::write(&path, text).unwrap();
        (legacy, path)
    }

    /// Whether the store holds `log`'s session yet.
    fn stored(persistence: &ProjectSessions, log: &SessionLog) -> bool {
        persistence
            .in_database(log.session_id())
            .expect("look up the session")
    }

    /// What a write to `log`'s stored session would change.
    fn fingerprint(log: &SessionLog) -> (DateTime<Utc>, u64) {
        let stored = log
            .storage_metadata()
            .expect("read metadata")
            .expect("a stored session");
        (stored.modified_at, stored.last_seq)
    }

    /// A store whose one session is a JSONL file that has not been imported:
    /// a system prompt and a user message. Returns the file's lines.
    fn migration_fixture() -> (TempDir, ProjectSessions, String, Vec<String>) {
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let (session_id, path) = test_support::jsonl_session(&persistence, |log| {
            log.set_system_prompt("fixture prompt".to_string())
                .expect("set system prompt");
            log.append(AgentId::Main, message_entry(user_text("fixture message")))
                .expect("add user message");
        });
        let records = std::fs::read_to_string(path)
            .expect("read fixture log")
            .lines()
            .map(str::to_string)
            .collect::<Vec<_>>();
        assert_eq!(records.len(), 2);
        (dir, persistence, session_id, records)
    }

    /// One thread: its owner, the thread it continues from, by
    /// its place in the list, with the position it continues at, and the ids
    /// of its messages.
    type Run = (AgentId, Option<(usize, u64)>, Vec<EntryId>);

    /// The threads the store holds for a session, in the order they
    /// started.
    fn stored_threads(persistence: &ProjectSessions, id: &str) -> Vec<Run> {
        let store = persistence.sqlite_reader().expect("open").expect("a store");
        let rows = store.threads(id).expect("read the threads");
        let place = |thread_id| {
            let mut ids = rows.iter().map(|row| row.id);
            ids.position(|id| id == thread_id).expect("a stored id")
        };
        let mut messages = vec![Vec::new(); rows.len()];
        let (_, records) = store.whole(id).expect("read the records");
        for (_, thread_id, record) in records {
            messages[place(thread_id)].push(record.id);
        }
        let runs = rows.iter().zip(messages).map(|(row, messages)| {
            let parent = row.parent.map(|(parent, at)| (place(parent), at));
            // A thread ends where the store says it does.
            let last = messages.last().expect("no thread is empty");
            assert_eq!(&row.last_entry_id, last);
            (row.owner, parent, messages)
        });
        runs.collect()
    }

    /// The threads a read of the whole session files its entries under,
    /// in the order they started.
    fn held_threads(log: &SessionLog) -> Vec<Run> {
        let all = log.all();
        assert_eq!(
            u64::try_from(all.len()).ok(),
            Some(log.last_seq()),
            "the whole session"
        );
        let threads = all.threads.iter().enumerate();
        let runs = threads.map(|(index, thread)| {
            let entries = all.range(1, u64::MAX);
            let own = entries.filter(|(_, filed, _)| *filed == index);
            let ids = own.map(|(_, _, entry)| entry.id.clone()).collect();
            (thread.owner, thread.parent, ids)
        });
        runs.collect()
    }

    /// The shape of every thread a log knows.
    fn thread_shapes(log: &SessionLog) -> Vec<(AgentId, Option<(usize, u64)>, u64, EntryId)> {
        let threads = log.threads.iter();
        threads
            .map(|thread| {
                (
                    thread.owner,
                    thread.parent,
                    log.timeline
                        .local(thread.id.expect("stored thread"), thread.tip),
                    thread.tip_id.clone(),
                )
            })
            .collect()
    }

    /// Append a session with meta entries, a branch started over at the
    /// system prompt, a branch from a message and a sub-agent run that goes
    /// on after it. Returns the threads it must form.
    fn a_branched_session(log: &mut SessionLog) -> Vec<Run> {
        let root = log.set_system_prompt("prompt".into()).expect("root").id;
        let env = LogEntryKind::EnvChange {
            env: env_map(&[("A", "1")]),
        };
        let created = log.append_legacy_meta(env).expect("creation metadata").id;
        let u1 = say(log, "u1").expect("u1").id;
        let a1 = log
            .append(AgentId::Main, message_entry(assistant_text("a1")))
            .expect("a1")
            .id;
        let spawn = log
            .append_subagent_spawn(
                1,
                a1.clone(),
                "task",
                "agent",
                None,
                true,
                &spawn_settings(),
                false,
            )
            .expect("spawn")
            .id;
        let s1 = log
            .append(AgentId::Sub(1), message_entry(user_text("task")))
            .expect("s1")
            .id;
        let u2 = say(log, "u2").expect("u2").id;
        let r = log
            .fork_branch(
                &root,
                vec![LogEntryKind::Message {
                    message: user_text("r1"),
                }],
                None,
            )
            .unwrap();
        let r1 = log.bind_branch(r).unwrap().head().cloned().unwrap();
        let b = log
            .fork_branch(
                &u1,
                vec![LogEntryKind::Message {
                    message: user_text("b1"),
                }],
                None,
            )
            .unwrap();
        let b1 = log.bind_branch(b).unwrap().head().cloned().unwrap();
        // The run goes on while the session is on the branch that shows it.
        let s2 = log
            .append(AgentId::Sub(1), message_entry(assistant_text("report")))
            .expect("s2")
            .id;
        let b2 = log
            .bind_branch(b)
            .unwrap()
            .append(AgentId::Main, message_entry(user_text("b2")))
            .unwrap()
            .id;
        vec![
            (AgentId::Main, None, vec![root, created, u1, a1, u2]),
            (AgentId::Sub(1), Some((0, 4)), vec![spawn, s1, s2]),
            (AgentId::Main, Some((0, 1)), vec![r1]),
            (AgentId::Main, Some((0, 3)), vec![b1, b2]),
        ]
    }

    /// The root thread with its meta entries, the branches and a
    /// sub-agent run are stored as the log filed them, and a reopened log
    /// knows them by the same parent pointers.
    #[tokio::test]
    async fn threads_round_trip_through_the_store_with_their_parent_pointers() {
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let mut log = SessionLog::create(&persistence).expect("create log");
        let expected = a_branched_session(&mut log);
        let id = log.session_id().to_owned();

        assert_eq!(held_threads(&log), expected);
        assert_eq!(stored_threads(&persistence, &id), expected);
        // Every thread was adopted under the id the store gave it.
        let adopted = log.threads.iter().map(|thread| thread.id);
        let stored = persistence.sqlite_reader().expect("open").expect("a store");
        let rows = stored.threads(&id).expect("threads");
        let ids: Vec<_> = rows.iter().map(|row| Some(row.id)).collect();
        assert_eq!(adopted.collect::<Vec<_>>(), ids);
        let (shapes, branch_id) = (thread_shapes(&log), *log.branch_ids().last().unwrap());
        drop(log);

        // Reopened, it has the same threads, and goes on filing under
        // them.
        let resumed = SessionLog::resume(&persistence, &id).expect("resume");
        assert_eq!(thread_shapes(&resumed), shapes);
        assert_eq!(resumed.head(), expected[0].2.last());
        assert_eq!(held_threads(&resumed), expected);
        let shared = Arc::new(tokio::sync::Mutex::new(resumed));
        let main = crate::Journal::new(Arc::clone(&shared));
        let branch = main.branch(branch_id).await.unwrap();
        let b3 = branch
            .record(|log| log.append(AgentId::Main, message_entry(user_text("b3"))))
            .await
            .unwrap()
            .id;
        let s3 = main
            .record(|log| log.append(AgentId::Sub(1), message_entry(user_text("more"))))
            .await
            .unwrap()
            .id;
        let resumed = shared.lock().await;
        let mut expected = expected;
        expected[3].2.push(b3);
        expected[1].2.push(s3);
        assert_eq!(stored_threads(&persistence, &id), expected);
        assert_eq!(held_threads(&resumed), expected);
    }

    /// Importing a JSONL session files its entries as appending them live
    /// did, and exports the same bytes.
    #[test]
    fn an_import_files_records_as_appending_them_does() {
        let dir = fresh_sessions_dir();
        let live = ProjectSessions::new(dir.path().join("live"));
        let mut log = SessionLog::create(&live).expect("create log");
        let expected = a_branched_session(&mut log);
        let id = log.session_id().to_owned();
        drop(log);
        let exported = live
            .export_jsonl(&id, &dir.path().join("exported"))
            .expect("export the live session");

        let imported = ProjectSessions::new(dir.path().join("imported"));
        assert_eq!(imported.import_jsonl(&exported).expect("import"), id);
        assert_eq!(stored_threads(&imported, &id), expected);
        assert_eq!(stored_threads(&imported, &id), stored_threads(&live, &id));
        let again = imported
            .export_jsonl(&id, &dir.path().join("again"))
            .expect("export the imported session");
        assert_eq!(
            std::fs::read(again).expect("read"),
            std::fs::read(exported).expect("read")
        );
        // The import selects the branch the live session was on.
        let head = SessionLog::resume(&live, &id)
            .expect("resume")
            .head()
            .cloned();
        let resumed = SessionLog::resume(&imported, &id).expect("resume");
        assert_eq!(resumed.head(), head.as_ref());
    }

    /// A session that is not stored yet stores nothing for settings alone.
    /// Once it is stored, each entry is committed as it is appended.
    #[test]
    fn a_stored_session_commits_every_record_as_it_is_appended() {
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());

        let mut log = SessionLog::create(&persistence).expect("create log");
        log.set_system_prompt("prompt".to_string())
            .expect("set system prompt");
        assert!(!stored(&persistence, &log), "a prompt starts no session");

        {
            log.append(AgentId::Main, message_entry(user_text("hi")))
                .expect("add user message");
        }
        let model_id = log
            .append(
                AgentId::Main,
                LogEntryKind::ModelChange {
                    provider: "prov".into(),
                    model_id: "model".into(),
                    context_window: 0,
                },
            )
            .expect("a model change")
            .id;
        let thinking_id = log
            .append(
                AgentId::Main,
                LogEntryKind::ThinkingChange {
                    level: "high".into(),
                },
            )
            .expect("a thinking change")
            .id;
        let session_id = log.session_id().to_string();
        // Dropped without any further append, as a crash would leave it.
        drop(log);

        let resumed = SessionLog::resume(&persistence, &session_id).expect("resume log");
        let settings: Vec<EntryId> = resumed
            .all()
            .entries_in_order()
            .iter()
            .filter(|e| {
                matches!(
                    e.entry,
                    LogEntryKind::ModelChange { .. } | LogEntryKind::ThinkingChange { .. }
                )
            })
            .map(|e| e.id.clone())
            .collect();
        assert_eq!(
            settings,
            vec![model_id, thinking_id],
            "both settings entries were committed, in append order"
        );
    }

    #[test]
    fn resume_requires_explicit_migration_even_for_a_valid_file() {
        let (_dir, persistence, session_id, _) = migration_fixture();
        assert!(matches!(
            SessionLog::resume(&persistence, &session_id),
            Err(SessionError::NotStored(id)) if id == session_id
        ));
        assert!(!persistence.in_database(&session_id).expect("look up"));
        persistence.migrate_jsonl(&session_id).expect("migrate");
        let resumed = SessionLog::resume(&persistence, &session_id).expect("resume");
        assert_eq!(resumed.all().entries_in_order().len(), 2);
    }

    #[test]
    fn migration_ignores_blank_and_whitespace_lines_including_crlf() {
        let (_dir, persistence, session_id, records) = migration_fixture();
        let path = crate::legacy::session_path(&persistence, &session_id);
        let expected_ids = records
            .iter()
            .map(|record| {
                serde_json::from_str::<LogEntry>(record)
                    .expect("fixture record")
                    .id
            })
            .collect::<Vec<_>>();
        std::fs::write(
            &path,
            format!("\r\n \t\r\n{}\r\n\n  \n{}\n\t \r\n", records[0], records[1]),
        )
        .expect("rewrite fixture log");

        persistence.migrate_jsonl(&session_id).expect("migrate");
        let resumed = SessionLog::resume(&persistence, &session_id).expect("resume log");

        let resumed_ids: Vec<_> = resumed
            .all()
            .entries_in_order()
            .iter()
            .map(|entry| entry.id.clone())
            .collect();
        assert_eq!(resumed_ids, expected_ids);
        assert_eq!(resumed.all().held(), 2);
    }

    /// A malformed entry that carries its framing newline is not an
    /// interrupted final write: an interrupted write cannot have produced its
    /// own delimiter. It refuses as corruption and mutates nothing, even when
    /// only whitespace follows it.
    #[test]
    fn migration_refuses_a_malformed_delimited_final_record_without_changing_bytes() {
        let (_dir, persistence, session_id, records) = migration_fixture();
        let path = crate::legacy::session_path(&persistence, &session_id);
        let bytes = format!("{}\n{}\n{{\"id\":\n \t\r\n\r\n", records[0], records[1]).into_bytes();
        std::fs::write(&path, &bytes).expect("rewrite fixture log");

        let err = persistence
            .migrate_jsonl(&session_id)
            .expect_err("a delimited malformed record is corruption");
        match err {
            SessionError::Corrupt(message) => {
                assert!(message.contains("line 3"), "{message}");
            }
            other => panic!("expected corrupt log, got {other}"),
        }
        assert_eq!(
            std::fs::read(&path).expect("source bytes"),
            bytes,
            "refusal changed the source bytes"
        );
    }

    /// A complete entry without a final newline is still imported.
    #[test]
    fn migration_adopts_a_complete_final_record_without_its_newline() {
        let (_dir, persistence, session_id, records) = migration_fixture();
        let path = crate::legacy::session_path(&persistence, &session_id);
        let bytes = format!("{}\n{}", records[0], records[1]).into_bytes();
        std::fs::write(&path, &bytes).expect("remove trailing newline");

        persistence.migrate_jsonl(&session_id).expect("migrate");
        let mut resumed = SessionLog::resume(&persistence, &session_id).expect("resume log");
        assert_eq!(resumed.all().entries_in_order().len(), 2);

        resumed
            .append(AgentId::Main, message_entry(user_text("after import")))
            .expect("append after import");
        drop(resumed);
        assert_eq!(std::fs::read(&path).expect("source bytes"), bytes);

        let again = SessionLog::resume(&persistence, &session_id).expect("later resume");
        assert_eq!(again.all().entries_in_order().len(), 3);
        assert_eq!(again.all().held(), 3);
    }

    /// An interrupted append leaves a strict prefix of one entry without its
    /// newline. Wherever the cut fell, including inside a multi-byte
    /// character, migration leaves the prefix out. The file keeps it.
    #[test]
    fn migration_drops_an_interrupted_final_record() {
        for which in 0..5 {
            let (_dir, persistence, session_id, records) = migration_fixture();
            let path = crate::legacy::session_path(&persistence, &session_id);
            let parent = serde_json::from_str::<LogEntry>(&records[1])
                .expect("parse fixture record")
                .id;
            let victim = LogEntry {
                id: "victim".to_string(),
                parent_id: Some(parent),
                timestamp: None,
                thread: ThreadKind::Main,
                agent_id: None,
                entry: LogEntryKind::Message {
                    message: user_text("caf\u{e9} with \"escapes\" and {braces}"),
                },
            };
            let line = serde_json::to_string(&victim).expect("serialize victim");
            let inside_e_acute = line.find('\u{e9}').expect("non-ascii payload") + 1;
            assert!(!line.is_char_boundary(inside_e_acute));
            let cut = [1, 8, line.len() / 2, inside_e_acute, line.len() - 1][which];
            let mut bytes = format!("{}\n{}\n", records[0], records[1]).into_bytes();
            bytes.extend_from_slice(&line.as_bytes()[..cut]);
            std::fs::write(&path, &bytes).expect("write cut fixture");

            persistence
                .migrate_jsonl(&session_id)
                .unwrap_or_else(|err| panic!("cut {cut}: {err}"));
            let log = SessionLog::resume(&persistence, &session_id).expect("resume");
            assert_eq!(log.all().entries_in_order().len(), 2, "cut {cut}");
            drop(log);
            assert_eq!(
                std::fs::read(&path).expect("source bytes"),
                bytes,
                "cut {cut}"
            );

            let again = SessionLog::resume(&persistence, &session_id).expect("later resume");
            assert_eq!(again.all().entries_in_order().len(), 2, "cut {cut}");
        }
    }

    /// An undelimited final line that no interrupted append could have
    /// produced refuses without touching a byte.
    #[test]
    fn migration_refuses_an_undelimited_final_line_that_is_not_a_record_prefix() {
        let (_dir, persistence, session_id, records) = migration_fixture();
        let path = crate::legacy::session_path(&persistence, &session_id);
        let base = format!("{}\n{}\n", records[0], records[1]);
        let tails: [&[u8]; 5] = [
            b"not json at all",
            b"{\"id\":\"x\",\"type\":\"unknown_record\"}",
            &[records[1].as_bytes(), b"}"].concat(),
            &[records[1].as_bytes(), records[1].as_bytes()].concat(),
            b"{\"id\":\"x\xff\",\"type\":\"message\"",
        ];
        for tail in tails {
            let bytes = [base.as_bytes(), tail].concat();
            std::fs::write(&path, &bytes).expect("write refused fixture");

            let err = persistence
                .migrate_jsonl(&session_id)
                .err()
                .unwrap_or_else(|| panic!("{tail:?} must refuse"));
            assert!(
                matches!(err, SessionError::UnsafeTail { .. }),
                "{tail:?}: {err}"
            );
            assert_eq!(
                std::fs::read(&path).expect("source bytes"),
                bytes,
                "{tail:?}: refusal changed the source bytes"
            );
        }
    }

    /// A duplicated line gives one entry two positions unless
    /// resume rejects it, which would project its message twice and hand
    /// the same entry id two seqs.
    #[test]
    fn migration_keeps_the_first_occurrence_of_a_duplicated_entry() {
        let (_dir, persistence, session_id, records) = migration_fixture();
        let path = crate::legacy::session_path(&persistence, &session_id);
        std::fs::write(
            &path,
            format!("{}\n{}\n{}\n", records[0], records[1], records[1]),
        )
        .expect("rewrite fixture log with a duplicated line");

        persistence.migrate_jsonl(&session_id).expect("migrate");
        let resumed = SessionLog::resume(&persistence, &session_id).expect("resume log");

        assert_eq!(
            resumed.all().entries_in_order().len(),
            2,
            "the duplicate is dropped"
        );
        assert_eq!(resumed.all().held(), 2);
        assert_eq!(resumed.last_seq(), 2, "positions count the entry once");

        // And a client is given the message once, at one position.
        let block = resumed.client_read().block(None).expect("read the block");
        let messages: Vec<u64> = block
            .entries
            .entries
            .iter()
            .filter(|placed| placed.entry.entry.is_message())
            .map(|placed| placed.seq)
            .collect();
        assert_eq!(messages.len(), 1, "got {messages:?}");
    }

    #[test]
    fn migration_refuses_a_duplicated_legacy_root_without_changing_bytes() {
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let session_id = "2000-01-01-00-00-00-000_9";
        let path = crate::legacy::session_path(&persistence, session_id);
        let root = LogEntry {
            id: "legacy-root".to_string(),
            parent_id: None,
            timestamp: None,
            thread: ThreadKind::Main,
            agent_id: None,
            entry: LogEntryKind::Message {
                message: user_text("legacy root"),
            },
        };
        let line = serde_json::to_string(&root).expect("legacy root JSON");
        // The missing final newline also proves corruption refusal does not
        // normalize a legacy source before returning.
        let bytes = format!("{line}\n{line}").into_bytes();
        std::fs::write(&path, &bytes).expect("write duplicated legacy root");

        let err = persistence
            .migrate_jsonl(session_id)
            .expect_err("a duplicated physical root is corruption");
        match err {
            SessionError::Corrupt(message) => assert_eq!(
                message,
                format!(
                    "{}:line 2: duplicate creation identity entry id legacy-root",
                    path.display()
                )
            ),
            other => panic!("expected corrupt log, got {other}"),
        }
        assert_eq!(
            std::fs::read(&path).expect("source bytes"),
            bytes,
            "migration changed the refused legacy log"
        );
    }

    #[test]
    fn create_mints_distinct_ids_and_claims_them_on_disk() {
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());

        let logs: Vec<SessionLog> = (0..12)
            .map(|_| SessionLog::create(&persistence).expect("create log"))
            .collect();
        let ids: std::collections::HashSet<&str> =
            logs.iter().map(|log| log.session_id()).collect();
        assert_eq!(ids.len(), logs.len(), "every create minted its own id");

        for log in &logs {
            assert!(
                !log.path().exists(),
                "no log file until the first punctuation append"
            );
            assert!(
                crate::lock::lock_path(dir.path(), log.session_id())
                    .expect("a minted id")
                    .exists(),
                "the claim is visible on the filesystem"
            );
        }
    }

    /// NOTE: this covers the cross-process hazard only as far as one
    /// process can. `create_new` is atomic across processes by
    /// definition, so an in-process assertion that a claimed id is
    /// refused is the honest test of it. Spawning a second aj process
    /// from a unit test would buy nothing beyond the same syscall.
    #[test]
    fn create_never_reuses_a_claimed_id() {
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let first = SessionLog::create(&persistence).expect("create log");

        let claimed = first.session_id().to_string();
        let minted = SessionLog::mint_session_id(dir.path(), claimed.parse().unwrap())
            .expect("minting near a claimed base succeeds");
        assert_ne!(minted, claimed, "the claimed id is refused");
        assert_eq!(uuid::Uuid::parse_str(&minted).unwrap().get_version_num(), 7);
    }

    #[test]
    fn migration_reports_physical_line_for_malformed_non_final_record() {
        let (_dir, persistence, session_id, records) = migration_fixture();
        let path = crate::legacy::session_path(&persistence, &session_id);
        std::fs::write(
            &path,
            format!(
                "{}\r\n \t\r\n{{\"id\":\r\n\r\n{}\r\n",
                records[0], records[1]
            ),
        )
        .expect("rewrite fixture log");

        let err = persistence
            .migrate_jsonl(&session_id)
            .expect_err("non-final malformed record must fail");

        match err {
            SessionError::Corrupt(message) => assert!(
                message.starts_with(&format!("{}:line 3:", path.display())),
                "unexpected corruption message: {message}"
            ),
            other => panic!("expected corrupt log, got {other}"),
        }
    }

    /// A physical line that is not UTF-8 can never be a current entry, so it
    /// refuses as corruption naming its line, leaving every byte in place.
    #[test]
    fn migration_reports_invalid_utf8_as_corruption_with_its_line() {
        let (_dir, persistence, session_id, records) = migration_fixture();
        let path = crate::legacy::session_path(&persistence, &session_id);
        let mut contents = records[0].as_bytes().to_vec();
        contents.extend_from_slice(b"\n\xff\n");
        std::fs::write(&path, &contents).expect("rewrite fixture log");

        let err = persistence
            .migrate_jsonl(&session_id)
            .expect_err("invalid UTF-8 must fail");

        match err {
            SessionError::Corrupt(message) => {
                assert!(
                    message.contains("line 2") && message.contains("not valid UTF-8"),
                    "{message}"
                );
            }
            other => panic!("expected corruption, got {other}"),
        }
        assert_eq!(
            std::fs::read(&path).expect("source bytes"),
            contents,
            "refusal changed the source bytes"
        );
    }

    /// The first malformed line names the failure even when later lines are
    /// also damaged: refusal is deterministic over the earliest defect.
    #[test]
    fn migration_reports_the_earliest_corruption_when_later_lines_are_also_damaged() {
        let (_dir, persistence, session_id, records) = migration_fixture();
        let path = crate::legacy::session_path(&persistence, &session_id);
        let mut contents = records[0].as_bytes().to_vec();
        contents.extend_from_slice(b"\n{\"id\":\n");
        contents.extend_from_slice(records[1].as_bytes());
        contents.extend_from_slice(b"\n\xff\n");
        std::fs::write(&path, &contents).expect("rewrite fixture log");

        let err = persistence
            .migrate_jsonl(&session_id)
            .expect_err("interior corruption must fail");

        match err {
            SessionError::Corrupt(message) => {
                assert!(message.contains("line 2"), "{message}");
            }
            other => panic!("expected corruption, got {other}"),
        }
        assert_eq!(
            std::fs::read(&path).expect("source bytes"),
            contents,
            "refusal changed the source bytes"
        );
    }

    /// A duplicated creation identity is corruption at its own line, and a
    /// later damaged line does not displace or reorder that refusal.
    #[test]
    fn migration_reports_a_duplicate_creation_identity_before_later_damage() {
        let (_dir, persistence, session_id, records) = migration_fixture();
        let path = crate::legacy::session_path(&persistence, &session_id);
        let mut contents = records[0].as_bytes().to_vec();
        contents.extend_from_slice(b"\n");
        contents.extend_from_slice(records[0].as_bytes());
        contents.extend_from_slice(b"\n");
        contents.extend_from_slice(records[1].as_bytes());
        contents.extend_from_slice(b"\n\xff\n");
        std::fs::write(&path, &contents).expect("rewrite fixture log");

        let err = persistence
            .migrate_jsonl(&session_id)
            .expect_err("duplicate creation identity must fail");

        match err {
            SessionError::Corrupt(message) => {
                assert!(message.contains("duplicate creation identity"), "{message}");
            }
            other => panic!("expected corruption, got {other}"),
        }
        assert_eq!(
            std::fs::read(&path).expect("source bytes"),
            contents,
            "refusal changed the source bytes"
        );
    }

    #[test]
    fn set_system_prompt_records_root_entry_in_memory() {
        // In-memory contract: after `set_system_prompt` the entry is
        // immediately visible to all read-side queries
        // (`system_prompt`, `system_prompt_id`, `len`, `entries`).
        // The deferred-disk-write behaviour is exercised separately
        // by [`set_system_prompt_alone_does_not_create_file`] and
        // [`the_first_message_stores_the_system_prompt_before_itself`].
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let mut log = SessionLog::create(&persistence).expect("create log");

        let id = log
            .set_system_prompt("hello world".to_string())
            .expect("set_system_prompt on empty log")
            .id;

        assert_eq!(log.system_prompt().unwrap().as_deref(), Some("hello world"));
        assert_eq!(log.system_prompt_id(), Some(&id));

        assert_eq!(log.len(), 1);
        let all = log.all();
        let entry = all.get(&id).expect("entry exists");
        assert!(matches!(entry.thread, ThreadKind::Meta));
        assert!(entry.parent_id.is_none());
        assert!(matches!(entry.entry, LogEntryKind::SystemPrompt { .. }));
    }

    #[test]
    fn set_system_prompt_alone_does_not_create_file() {
        // A session that only sees a system-prompt append must leave
        // no file in the sessions directory — that's the property
        // that prevents accumulating empty sessions when the user
        // opens the TUI and quits before submitting anything.
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let mut log = SessionLog::create(&persistence).expect("create log");
        log.set_system_prompt("p".to_string()).expect("set sp");

        assert!(
            !stored(&persistence, &log),
            "system-prompt-only log must not materialise a session"
        );
    }

    #[test]
    fn the_first_message_stores_the_system_prompt_before_itself() {
        // The system prompt waits for the first message and is stored
        // before it, in the same transaction, so the stored order is the
        // order in memory. Resume and check both entries are present in
        // that order.
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());

        let session_id = {
            let mut log = SessionLog::create(&persistence).expect("create log");
            log.set_system_prompt("the prompt".to_string())
                .expect("set sp");

            assert!(!stored(&persistence, &log), "nothing stored before flush");

            {
                log.append(AgentId::Main, message_entry(user_text("hi")))
                    .expect("first user message");
            }

            assert!(stored(&persistence, &log), "stored after first punctuation");
            log.session_id().to_string()
        };

        let resumed = SessionLog::resume(&persistence, &session_id).expect("resume");
        let all = resumed.all();
        let entries = all.entries_in_order();
        assert_eq!(entries.len(), 2);
        assert!(matches!(
            entries[0].entry,
            LogEntryKind::SystemPrompt { .. }
        ));
        assert!(matches!(entries[1].entry, LogEntryKind::Message { .. }));
    }

    #[test]
    fn set_system_prompt_rejects_non_empty_log() {
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let mut log = SessionLog::create(&persistence).expect("create log");

        {
            log.append(AgentId::Main, message_entry(user_text("hi")))
                .expect("first user message");
        }

        let err = log
            .set_system_prompt("too late".to_string())
            .expect_err("must fail on non-empty log");
        assert!(matches!(err, SessionError::InvalidAppend(_)));
    }

    #[test]
    fn first_user_message_anchors_to_system_prompt_root() {
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let mut log = SessionLog::create(&persistence).expect("create log");

        let sp_id = log
            .set_system_prompt("the prompt".to_string())
            .expect("set system prompt")
            .id;

        let user_id = log
            .append(AgentId::Main, message_entry(user_text("hi")))
            .expect("user msg")
            .id;

        let all = log.all();
        let user_entry = all.get(&user_id).expect("user entry exists");
        assert_eq!(user_entry.parent_id.as_ref(), Some(&sp_id));
    }

    #[test]
    fn latest_leaf_user_skips_system_prompt() {
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let mut log = SessionLog::create(&persistence).expect("create log");

        log.set_system_prompt("p".to_string()).expect("set sp");

        assert!(log.latest_leaf(AgentId::Main).is_none());

        let user_id = log
            .append(AgentId::Main, message_entry(user_text("hi")))
            .expect("user msg")
            .id;

        assert_eq!(log.latest_leaf(AgentId::Main).as_ref(), Some(&user_id));
    }

    #[test]
    fn linearize_user_walks_past_system_prompt() {
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let mut log = SessionLog::create(&persistence).expect("create log");
        log.set_system_prompt("p".to_string()).expect("set sp");

        let user_id = log
            .append(AgentId::Main, message_entry(user_text("hi")))
            .expect("user msg")
            .id;

        let convo = log.all().linearize(&user_id, AgentId::Main);
        // SystemPrompt must not appear in a Main-thread linearization;
        // only the user message should be present.
        assert_eq!(convo.entries().len(), 1);
        assert!(matches!(
            convo.entries()[0].entry,
            LogEntryKind::Message { .. }
        ));
        assert_eq!(convo.message_count(), 1);
        assert_eq!(convo.messages(TaskNotification::as_stored).len(), 1);
    }

    /// The store files every entry under its parent, so a JSONL file whose
    /// parent link names no earlier entry (a hand-edited file) cannot be
    /// imported. It is refused and left as it was.
    #[test]
    fn migration_refuses_a_broken_parent_link() {
        let (_dir, persistence, session_id, records) = migration_fixture();
        let path = crate::legacy::session_path(&persistence, &session_id);
        let mut orphan: serde_json::Value = serde_json::from_str(&records[1]).expect("json");
        orphan["parent_id"] = serde_json::json!("deadbeef");
        let bytes = format!("{}\n{orphan}\n", records[0]).into_bytes();
        std::fs::write(&path, &bytes).expect("rewrite");

        let err = persistence
            .migrate_jsonl(&session_id)
            .expect_err("an orphan cannot be filed");
        assert!(
            matches!(&err, SessionError::Corrupt(reason) if reason.contains("deadbeef")),
            "{err}"
        );
        assert!(!persistence.in_database(&session_id).expect("look up"));
        assert_eq!(std::fs::read(&path).expect("source bytes"), bytes);
    }

    #[test]
    fn resume_preserves_system_prompt() {
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());

        let session_id = {
            let mut log = SessionLog::create(&persistence).expect("create log");
            log.set_system_prompt("persisted prompt".to_string())
                .expect("set sp");
            {
                log.append(AgentId::Main, message_entry(user_text("hi")))
                    .expect("user msg");
            }
            log.session_id().to_string()
        };

        let resumed = SessionLog::resume(&persistence, &session_id).expect("resume log");
        assert_eq!(
            resumed.system_prompt().unwrap().as_deref(),
            Some("persisted prompt")
        );
        assert!(resumed.system_prompt_id().is_some());
        assert!(resumed.latest_leaf(AgentId::Main).is_some());
    }

    #[test]
    fn subagent_thread_attaches_to_existing_user_chain() {
        // A subagent's first message attaches to the main-thread parent
        // it was spawned from; subagent linearization only collects
        // subagent entries.
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let mut log = SessionLog::create(&persistence).expect("create log");
        log.set_system_prompt("p".to_string()).expect("set sp");

        let user_id = log
            .append(AgentId::Main, message_entry(user_text("hi")))
            .expect("user msg")
            .id;

        let sub_id = {
            log.start_run(1, user_id.clone(), message_entry(user_text("subtask")))
                .expect("subagent prompt")
                .id
        };

        let convo = log.all().linearize(&sub_id, AgentId::Sub(1));
        assert_eq!(convo.entries().len(), 1);
    }

    #[test]
    fn direct_message_append_compacts_storage_and_expands_resume_projections() {
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let mut log = SessionLog::create(&persistence).expect("create log");
        log.set_system_prompt("sys".into()).expect("set sp");

        let content = "persisted model-facing content\n".repeat(40);
        let body = format!("{content}\n");
        let live_message =
            detailed_text_tool_result("tu-1", "read_file", &content, "read_file large.txt", &body);
        {
            log.append(AgentId::Main, message_entry(user_text("read it")))
                .expect("user msg");
            log.append(
                AgentId::Main,
                message_entry(assistant_tool_use("tu-1", "read_file")),
            )
            .expect("assistant msg");
            log.append(AgentId::Main, message_entry(live_message.clone()))
                .expect("tool result entry");
        }

        let live_details = agent_tool_result_details(&live_message);
        assert_eq!(live_details["body"], body);
        assert!(live_details.get("body_ref").is_none());

        let all = log.all();
        let raw_entry = all
            .entries_in_order()
            .into_iter()
            .find(|entry| {
                matches!(
                    &entry.entry,
                    LogEntryKind::Message { message }
                        if matches!(message.as_stored_wire(), Some(Message::ToolResult(_)))
                )
            })
            .expect("stored tool result");
        let LogEntryKind::Message { message } = &raw_entry.entry else {
            unreachable!("matched message entry");
        };
        let raw_details = agent_tool_result_details(message);
        assert_eq!(raw_details["body_ref"]["source"], "content_text");
        assert_eq!(raw_details["body_ref"]["append_newline"], true);
        assert!(raw_details.get("body").is_none());

        let session_id = log.session_id().to_string();
        drop(log);
        let resumed = SessionLog::resume(&persistence, &session_id).expect("resume log");
        let head = resumed.latest_leaf(AgentId::Main).expect("head");
        let branch = resumed.all().linearize(&head, AgentId::Main);

        let raw_resumed = branch
            .entries()
            .iter()
            .find_map(|entry| match &entry.entry {
                LogEntryKind::Message { message }
                    if matches!(message.as_stored_wire(), Some(Message::ToolResult(_))) =>
                {
                    Some(agent_tool_result_details(message))
                }
                _ => None,
            })
            .expect("raw resumed tool result");
        assert!(raw_resumed.get("body").is_none());
        assert_eq!(raw_resumed["body_ref"]["source"], "content_text");

        let agent_messages = branch.agent_messages();
        let projected_agent = agent_messages
            .iter()
            .find(|message| matches!(message.as_stored_wire(), Some(Message::ToolResult(_))))
            .expect("projected agent tool result");
        let projected_agent_details = agent_tool_result_details(projected_agent);
        assert_eq!(projected_agent_details["summary"], "read_file large.txt");
        assert_eq!(projected_agent_details["body"], body);
        assert!(projected_agent_details.get("body_ref").is_none());

        let messages = branch.messages(TaskNotification::as_stored);
        let projected_wire = messages
            .iter()
            .find(|message| matches!(message, Message::ToolResult(_)))
            .expect("projected wire tool result");
        let projected_wire_details = wire_tool_result_details(projected_wire);
        assert_eq!(projected_wire_details["summary"], "read_file large.txt");
        assert_eq!(projected_wire_details["body"], body);
        assert!(projected_wire_details.get("body_ref").is_none());

        let last = branch
            .messages(TaskNotification::as_stored)
            .pop()
            .expect("last message");
        assert_eq!(wire_tool_result_details(&last)["body"], body);
    }

    #[test]
    fn task_notification_round_trips_as_typed_kind_through_resume() {
        use aj_agent::message::AgentMessageKind;

        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let mut log = SessionLog::create(&persistence).expect("create log");
        log.set_system_prompt("p".into()).expect("system prompt");
        {
            log.append(AgentId::Main, message_entry(user_text("hi")))
                .expect("user message");
            log.append(
                AgentId::Main,
                message_entry(task_notification_msg("exit code 0")),
            )
            .expect("task notification");
        }
        let session_id = log.session_id().to_string();
        drop(log);

        // Resume from disk: the notice deserializes back to the typed
        // kind, not a plain user entry.
        let resumed = SessionLog::resume(&persistence, &session_id).expect("resume log");
        let head = resumed.latest_leaf(AgentId::Main).expect("head");
        let branch = resumed.all().linearize(&head, AgentId::Main);

        let agent_messages = branch.agent_messages();
        match &agent_messages.last().expect("a message").kind {
            AgentMessageKind::TaskNotification(n) => {
                assert_eq!(n.label, "cargo build");
                assert_eq!(n.body, "exit code 0");
            }
            other => panic!("expected TaskNotification, got {other:?}"),
        }

        // It still projects onto the wire as the framed user message the
        // model expects.
        let messages = branch.messages(TaskNotification::as_stored);
        match messages.last().expect("a wire message") {
            Message::User(u) => match &u.content[0] {
                UserContent::Text(t) => assert_eq!(
                    t.text,
                    "<task-notification>\nexit code 0\n</task-notification>"
                ),
                other => panic!("expected text, got {other:?}"),
            },
            other => panic!("expected framed user projection, got {other:?}"),
        }
    }

    #[test]
    fn add_message_tool_result_round_trips_through_resume() {
        // ToolResult messages serialize with their structured details
        // preserved on disk and rehydrate equivalently on resume.
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let mut log = SessionLog::create(&persistence).expect("create log");
        log.set_system_prompt("sys".into()).expect("set sp");

        let mut tr = ToolResultMessage::text("tu-1", "ping", "pong", false);
        tr.details = Some(serde_json::json!({
            "kind": "text",
            "summary": "ping",
            "body": "pong",
        }));
        let tool_result_msg = AgentMessage::wire(Message::ToolResult(tr));

        {
            log.append(AgentId::Main, message_entry(user_text("hi")))
                .expect("user msg");
            log.append(
                AgentId::Main,
                message_entry(assistant_tool_use("tu-1", "ping")),
            )
            .expect("assistant msg");
            log.append(AgentId::Main, message_entry(tool_result_msg))
                .expect("tool result entry");
        }

        let session_id = log.session_id().to_string();
        drop(log);
        let resumed = SessionLog::resume(&persistence, &session_id).expect("resume log");

        let head = resumed
            .latest_leaf(AgentId::Main)
            .expect("main-thread head exists");
        let convo = resumed.all().linearize(&head, AgentId::Main);

        // Three wire messages: user, assistant, tool_result.
        assert_eq!(convo.message_count(), 3);
        let messages = convo.messages(TaskNotification::as_stored);
        assert_eq!(messages.len(), 3);
        match &messages[2] {
            Message::ToolResult(tr) => {
                assert_eq!(tr.tool_call_id, "tu-1");
                assert!(tr.details.is_some());
                assert_eq!(tr.details.as_ref().unwrap()["summary"], "ping");
            }
            other => panic!("expected ToolResult, got {other:?}"),
        }
    }

    #[test]
    fn message_id_is_adopted_as_entry_id_and_survives_resume() {
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let mut log = SessionLog::create(&persistence).expect("create log");
        log.set_system_prompt("sys".into()).expect("set sp");

        // A live message mints its own id; capture it before the append
        // takes ownership.
        let message = user_text("hi");
        let message_id = message.id().to_string();
        assert!(!message_id.is_empty(), "live messages mint an id");

        let entry_id = log
            .append(AgentId::Main, message_entry(message))
            .expect("user msg")
            .id;
        assert_eq!(entry_id, message_id, "append adopts the message id");

        let session_id = log.session_id().to_string();
        drop(log);
        let resumed = SessionLog::resume(&persistence, &session_id).expect("resume");

        let all = resumed.all();
        let entry = all
            .entries_in_order()
            .into_iter()
            .find(|entry| matches!(entry.entry, LogEntryKind::Message { .. }))
            .expect("reloaded message entry");
        assert_eq!(entry.id, message_id, "entry id is stable across resume");
        let LogEntryKind::Message { message } = &entry.entry else {
            unreachable!("matched a message entry");
        };
        assert_eq!(
            message.id(),
            entry.id,
            "resume backfills the message id from the entry id"
        );
    }

    #[test]
    fn resume_backfills_message_ids_on_legacy_8hex_file() {
        // A hand-built legacy fixture: 8-hex entry ids and bare wire
        // messages with no `id` field, the real shape of old files.
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let session_id = "2000-01-01-00-00-00-000";

        let root = LogEntry {
            id: "0000aaaa".to_string(),
            parent_id: None,
            timestamp: None,
            thread: ThreadKind::Main,
            agent_id: None,
            entry: LogEntryKind::Message {
                message: user_text("hi"),
            },
        };
        let child = LogEntry {
            id: "1111bbbb".to_string(),
            parent_id: Some("0000aaaa".to_string()),
            timestamp: None,
            thread: ThreadKind::Main,
            agent_id: None,
            entry: LogEntryKind::Message {
                message: assistant_text("hello"),
            },
        };
        let root_line = serde_json::to_string(&root).expect("serialize root");
        let child_line = serde_json::to_string(&child).expect("serialize child");

        // The wire message is `#[serde(skip)]` on its id, so the nested
        // `message` object carries none: this is what old files look like.
        let root_json: serde_json::Value = serde_json::from_str(&root_line).unwrap();
        assert!(
            root_json["message"].get("id").is_none(),
            "legacy fixture must not carry an id inside the wire message"
        );

        std::fs::write(
            crate::legacy::session_path(&persistence, session_id),
            format!("{root_line}\n{child_line}\n"),
        )
        .expect("write legacy fixture");

        let (_, migrated_id) = persistence
            .migrate_jsonl_with_id(session_id)
            .expect("migrate");
        let migrated_id = migrated_id.expect("new session id");
        let session = uuid::Uuid::parse_str(&migrated_id).unwrap();
        assert_eq!(session.get_version_num(), 7);
        assert_eq!(
            crate::session_created_at(&migrated_id),
            crate::session_created_at(session_id)
        );
        let resumed = SessionLog::resume(&persistence, &migrated_id).expect("resume");
        let all = resumed.all();
        let entries = all.entries_in_order();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1].parent_id.as_ref(), Some(&entries[0].id));
        for entry in entries {
            let LogEntryKind::Message { message } = &entry.entry else {
                panic!("expected a message");
            };
            assert_eq!(
                uuid::Uuid::parse_str(&entry.id).unwrap().get_version_num(),
                7
            );
            assert_eq!(
                message.id(),
                entry.id,
                "remapped entry id becomes the message id"
            );
        }
    }

    #[test]
    fn duplicate_message_id_append_errors() {
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let mut log = SessionLog::create(&persistence).expect("create log");
        log.set_system_prompt("sys".into()).expect("set sp");

        let m1 = user_text("first");
        let mut m2 = user_text("second");
        m2.set_id(m1.id().to_string());

        log.append(AgentId::Main, message_entry(m1))
            .expect("append m1");
        let err = log
            .append(AgentId::Main, message_entry(m2))
            .expect_err("duplicate id must error");
        assert!(
            matches!(err, SessionError::InvalidAppend(_)),
            "expected InvalidAppend on a duplicate adopted id, got {err}"
        );
    }

    fn assistant_from(provider: &str, model: &str) -> AgentMessage {
        AgentMessage::wire(Message::Assistant(AssistantMessage {
            content: vec![AssistantContent::Text(TextContent {
                text: "ok".to_string(),
                text_signature: None,
            })],
            provider: provider.to_string(),
            model: model.to_string(),
            ..AssistantMessage::empty()
        }))
    }

    #[test]
    fn settings_entries_round_trip_through_resume() {
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let session_id = {
            let mut log = SessionLog::create(&persistence).expect("create log");
            log.set_system_prompt("p".into()).expect("set sp");
            log.append(
                AgentId::Main,
                LogEntryKind::ModelChange {
                    provider: "anthropic".into(),
                    model_id: "claude-x".into(),
                    context_window: 200_000,
                },
            )
            .expect("model change");
            log.append(
                AgentId::Main,
                LogEntryKind::ThinkingChange {
                    level: "high".into(),
                },
            )
            .expect("thinking change");
            log.append(
                AgentId::Main,
                LogEntryKind::SpeedChange {
                    speed: "fast".into(),
                },
            )
            .expect("speed change");
            log.append(
                AgentId::Main,
                LogEntryKind::VerbosityChange {
                    verbosity: "high".into(),
                },
            )
            .expect("verbosity change");
            {
                log.append(AgentId::Main, message_entry(user_text("hi")))
                    .expect("user msg");
            }
            log.session_id().to_string()
        };

        let resumed = SessionLog::resume(&persistence, &session_id).expect("resume");
        let all = resumed.all();
        let entries = all.entries_in_order();
        assert_eq!(entries.len(), 6);
        match &entries[1].entry {
            LogEntryKind::ModelChange {
                provider,
                model_id,
                context_window,
            } => {
                assert_eq!(provider, "anthropic");
                assert_eq!(model_id, "claude-x");
                assert_eq!(*context_window, 200_000);
            }
            other => panic!("expected ModelChange, got {other:?}"),
        }
        match &entries[2].entry {
            LogEntryKind::ThinkingChange { level } => assert_eq!(level, "high"),
            other => panic!("expected ThinkingChange, got {other:?}"),
        }
        match &entries[3].entry {
            LogEntryKind::SpeedChange { speed } => assert_eq!(speed, "fast"),
            other => panic!("expected SpeedChange, got {other:?}"),
        }
        match &entries[4].entry {
            LogEntryKind::VerbosityChange { verbosity } => assert_eq!(verbosity, "high"),
            other => panic!("expected VerbosityChange, got {other:?}"),
        }
    }

    #[test]
    fn settings_alone_do_not_store_a_session() {
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let mut log = SessionLog::create(&persistence).expect("create log");
        log.set_system_prompt("p".into()).expect("set sp");
        log.append(
            AgentId::Main,
            LogEntryKind::ModelChange {
                provider: "openai".into(),
                model_id: "gpt-x".into(),
                context_window: 0,
            },
        )
        .expect("model change");
        log.append(
            AgentId::Main,
            LogEntryKind::ThinkingChange {
                level: "off".into(),
            },
        )
        .expect("thinking change");

        assert!(
            !stored(&persistence, &log),
            "settings-only log must not materialise a session"
        );

        {
            log.append(AgentId::Main, message_entry(user_text("hi")))
                .expect("user msg");
        }
        assert!(stored(&persistence, &log), "stored after first punctuation");

        let resumed = SessionLog::resume(&persistence, log.session_id()).expect("resume");
        let all = resumed.all();
        let entries = all.entries_in_order();
        assert!(matches!(
            entries[0].entry,
            LogEntryKind::SystemPrompt { .. }
        ));
        assert!(matches!(entries[1].entry, LogEntryKind::ModelChange { .. }));
        assert!(matches!(
            entries[2].entry,
            LogEntryKind::ThinkingChange { .. }
        ));
        assert!(matches!(entries[3].entry, LogEntryKind::Message { .. }));
    }

    #[test]
    fn env_change_round_trips_with_its_stable_tag_and_starts_no_session() {
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let expected = env_map(&[
            ("BEADS_ACTOR", "session-actor"),
            ("SECRET_TOKEN", "hunter2"),
        ]);
        let mut log = SessionLog::create(&persistence).expect("create log");
        log.set_system_prompt("p".into()).expect("set sp");
        let env_ref = log
            .append(
                AgentId::Main,
                LogEntryKind::EnvChange {
                    env: expected.clone(),
                },
            )
            .expect("append env seed");
        assert!(
            !stored(&persistence, &log),
            "an env seed with no message must not materialize a session"
        );
        let all = log.all();
        let stored = all.get(&env_ref.id).expect("env entry in memory");
        assert!(
            !stored.entry.is_work(),
            "EnvChange must buffer like the other creation seeds"
        );

        {
            log.append(AgentId::Main, message_entry(user_text("hi")))
                .expect("punctuation");
        }
        let session_id = log.session_id().to_string();
        let encoded = persistence
            .read_entries(&session_id)
            .expect("read the stored session")
            .iter()
            .map(|entry| serde_json::to_value(entry).expect("entry JSON"))
            .find(|entry| entry["id"] == env_ref.id)
            .expect("env record in the store");
        assert_eq!(encoded["type"], "env_change");
        assert_eq!(
            encoded["env"],
            serde_json::to_value(&expected).expect("expected env serializes")
        );

        drop(log);
        let resumed = SessionLog::resume(&persistence, &session_id).expect("resume");
        let all = resumed.all();
        let LogEntryKind::EnvChange { env } = &all
            .entries_in_order()
            .into_iter()
            .find(|entry| entry.id == env_ref.id)
            .expect("resumed env entry")
            .entry
        else {
            panic!("env_change tag did not deserialize as EnvChange");
        };
        assert_eq!(env, &expected);
        assert_eq!(resumed.state().unwrap().session_env(), Some(&expected));
    }

    #[test]
    fn env_extraction_distinguishes_absent_from_explicitly_empty() {
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());

        let mut absent = SessionLog::create(&persistence).expect("create absent log");
        absent.set_system_prompt("p".into()).expect("set sp");
        {
            absent
                .append(AgentId::Main, message_entry(user_text("no env")))
                .expect("user");
        }
        assert_eq!(
            absent.state().unwrap().session_env(),
            None,
            "a log with no EnvChange must extract None"
        );

        let mut empty = SessionLog::create(&persistence).expect("create empty log");
        empty.set_system_prompt("p".into()).expect("set sp");
        empty
            .append(
                AgentId::Main,
                LogEntryKind::EnvChange {
                    env: BTreeMap::new(),
                },
            )
            .expect("append explicit empty env");
        {
            empty
                .append(AgentId::Main, message_entry(user_text("empty env")))
                .expect("user");
        }
        assert_eq!(
            empty.state().unwrap().session_env(),
            Some(&BTreeMap::new()),
            "a recorded empty EnvChange must extract Some(empty)"
        );
    }

    #[test]
    fn session_env_validation_is_exact_and_migration_refuses_invalid_identity_without_writes() {
        let distinct_case = env_map(&[("AJ_CASE", "upper"), ("aj_case", "lower")]);
        validate_session_env(&distinct_case).expect("supported hosts keep exact key spelling");

        for (env, expected) in [
            (env_map(&[("", "value")]), "is empty"),
            (env_map(&[("BAD=KEY", "value")]), "contains '='"),
            (env_map(&[("BAD\0KEY", "value")]), "contains NUL"),
            (env_map(&[("KEY", "bad\0value")]), "contains NUL"),
        ] {
            let err = validate_session_env(&env).expect_err("invalid map is refused");
            assert!(err.to_string().contains(expected), "{err}");
            let dir = fresh_sessions_dir();
            let persistence = ProjectSessions::new(dir.path().to_path_buf());
            let mut log = SessionLog::create(&persistence).expect("create");
            log.set_system_prompt("p".into()).expect("root");
            log.append(
                AgentId::Main,
                LogEntryKind::EnvChange {
                    env: BTreeMap::new(),
                },
            )
            .expect("valid seed");
            let before = log.len();
            let err = log
                .append(AgentId::Main, LogEntryKind::EnvChange { env })
                .expect_err("invalid edit");
            assert!(matches!(err, SessionError::InvalidAppend(_)));
            assert_eq!(log.len(), before);
            assert_eq!(log.state().unwrap().session_env(), Some(&BTreeMap::new()));
        }

        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let session_id = "2000-01-01-00-00-00-000";
        let path = crate::legacy::session_path(&persistence, session_id);
        let root = LogEntry {
            id: "root".to_string(),
            parent_id: None,
            timestamp: None,
            thread: ThreadKind::Meta,
            agent_id: None,
            entry: LogEntryKind::SystemPrompt { text: "p".into() },
        };
        for thread in [ThreadKind::Main, ThreadKind::Meta] {
            let invalid_env = LogEntry {
                id: "env".to_string(),
                parent_id: Some("root".to_string()),
                timestamp: None,
                thread,
                agent_id: None,
                entry: LogEntryKind::EnvChange {
                    env: env_map(&[("", "value")]),
                },
            };
            let message = LogEntry {
                id: "message".to_string(),
                parent_id: Some("root".to_string()),
                timestamp: None,
                thread: ThreadKind::Main,
                agent_id: None,
                entry: LogEntryKind::Message {
                    message: user_text("hi"),
                },
            };
            let bytes = format!(
                "{}\n{}\n{}",
                serde_json::to_string(&root).expect("root"),
                serde_json::to_string(&invalid_env).expect("env"),
                serde_json::to_string(&message).expect("message")
            )
            .into_bytes();
            std::fs::write(&path, &bytes)
                .expect("write invalid recorded env without final newline");

            let err = persistence
                .migrate_jsonl(session_id)
                .expect_err("invalid recorded identity is corruption");
            assert!(
                err.to_string().contains("environment key \"\" is empty"),
                "{err}"
            );
            assert_eq!(
                std::fs::read(&path).expect("source bytes"),
                bytes,
                "validation ran after migration normalized the source file"
            );
        }
    }

    #[test]
    fn append_refuses_a_system_prompt_outside_the_meta_root_boundary() {
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let mut log = SessionLog::create(&persistence).expect("create log");

        // The system prompt is the session's. An append files it as a meta
        // entry, so the one wrong thread a caller can name is a sub-agent's.
        let err = log
            .append(
                AgentId::Sub(1),
                LogEntryKind::SystemPrompt {
                    text: "wrong-thread root".to_string(),
                },
            )
            .expect_err("a sub-agent's system prompt is not a legal creation root");
        assert!(matches!(err, SessionError::InvalidAppend(_)), "{err}");
        assert!(log.is_empty(), "the refused root entered the in-memory log");
        assert!(
            !log.path().exists(),
            "the refused root published a session file"
        );

        let root = log
            .set_system_prompt("valid root".to_string())
            .expect("the refused append leaves the log reusable");
        let all = log.all();
        let stored = all.get(&root.id).expect("stored valid root");
        assert_eq!(stored.thread, ThreadKind::Meta);
        assert_eq!(stored.parent_id, None);

        let err = log
            .append(
                AgentId::Main,
                LogEntryKind::SystemPrompt {
                    text: "second prompt".to_string(),
                },
            )
            .expect_err("a second root-parented meta system prompt is not legal");
        assert!(matches!(err, SessionError::InvalidAppend(_)), "{err}");
        assert_eq!(log.len(), 1, "the refused second prompt entered the log");
        assert_eq!(
            log.system_prompt().unwrap().as_deref(),
            Some("valid root"),
            "the refused prompt displaced the creation root"
        );
    }

    #[test]
    fn migration_refuses_a_non_meta_system_prompt_without_an_env_record() {
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let session_id = "2000-01-01-00-00-00-000_8";
        let root = LogEntry {
            id: "root".to_string(),
            parent_id: None,
            timestamp: None,
            thread: ThreadKind::Main,
            agent_id: None,
            entry: LogEntryKind::SystemPrompt { text: "p".into() },
        };
        let message = LogEntry {
            id: "message".to_string(),
            parent_id: Some("root".to_string()),
            timestamp: None,
            thread: ThreadKind::Main,
            agent_id: None,
            entry: LogEntryKind::Message {
                message: user_text("punctuation"),
            },
        };
        let bytes = format!(
            "{}\n{}\n",
            serde_json::to_string(&root).expect("root JSON"),
            serde_json::to_string(&message).expect("message JSON"),
        )
        .into_bytes();
        let path = crate::legacy::session_path(&persistence, session_id);
        std::fs::write(&path, &bytes).expect("write malformed prompt layout");

        let err = persistence
            .migrate_jsonl(session_id)
            .expect_err("a non-meta system prompt is corruption without EnvChange too");
        assert!(matches!(err, SessionError::Corrupt(_)), "{err}");
        assert_eq!(
            std::fs::read(&path).expect("source bytes"),
            bytes,
            "migration changed malformed system-prompt layout"
        );
    }

    #[test]
    fn migration_refuses_every_malformed_env_creation_layout_without_changing_bytes() {
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let root = LogEntry {
            id: "root".to_string(),
            parent_id: None,
            timestamp: None,
            thread: ThreadKind::Meta,
            agent_id: None,
            entry: LogEntryKind::SystemPrompt { text: "p".into() },
        };
        let message = LogEntry {
            id: "message".to_string(),
            parent_id: Some("root".to_string()),
            timestamp: None,
            thread: ThreadKind::Main,
            agent_id: None,
            entry: LogEntryKind::Message {
                message: user_text("punctuation"),
            },
        };
        let env_entry = |id: &str, parent: &str, thread: ThreadKind| LogEntry {
            id: id.to_string(),
            parent_id: Some(parent.to_string()),
            timestamp: None,
            thread,
            agent_id: None,
            entry: LogEntryKind::EnvChange {
                env: env_map(&[("BEADS_ACTOR", "session-actor")]),
            },
        };
        let cases = [
            (
                "2000-01-01-00-00-00-000_9",
                vec![
                    root.clone(),
                    env_entry("env", "root", ThreadKind::Meta),
                    env_entry("env", "root", ThreadKind::Meta),
                    message.clone(),
                ],
            ),
            (
                "2000-01-01-00-00-00-000_1",
                vec![
                    root.clone(),
                    message.clone(),
                    env_entry("env", "root", ThreadKind::Meta),
                ],
            ),
            (
                "2000-01-01-00-00-00-000_2",
                vec![
                    root.clone(),
                    env_entry("env", "root", ThreadKind::Sub),
                    message.clone(),
                ],
            ),
            (
                "2000-01-01-00-00-00-000_3",
                vec![
                    root.clone(),
                    env_entry("env", "wrong-parent", ThreadKind::Meta),
                    message.clone(),
                ],
            ),
            (
                "2000-01-01-00-00-00-000_4",
                vec![
                    root.clone(),
                    env_entry("env-1", "root", ThreadKind::Meta),
                    env_entry("env-2", "root", ThreadKind::Meta),
                    message.clone(),
                ],
            ),
            (
                "2000-01-01-00-00-00-000_5",
                vec![root.clone(), env_entry("env", "root", ThreadKind::Meta)],
            ),
            (
                "2000-01-01-00-00-00-000_6",
                vec![
                    root.clone(),
                    env_entry("root", "root", ThreadKind::Meta),
                    message.clone(),
                ],
            ),
            (
                "2000-01-01-00-00-00-000_7",
                vec![
                    root,
                    env_entry("env", "root", ThreadKind::Meta),
                    LogEntry {
                        id: "second-prompt".to_string(),
                        parent_id: Some("root".to_string()),
                        timestamp: None,
                        thread: ThreadKind::Meta,
                        agent_id: None,
                        entry: LogEntryKind::SystemPrompt {
                            text: "ambiguous".to_string(),
                        },
                    },
                    message,
                ],
            ),
        ];

        for (session_id, entries) in cases {
            let bytes = entries
                .iter()
                .map(|entry| serde_json::to_string(entry).expect("entry JSON"))
                .collect::<Vec<_>>()
                .join("\n")
                .into_bytes();
            let path = crate::legacy::session_path(&persistence, session_id);
            std::fs::write(&path, &bytes).expect("write malformed env layout");
            let err = persistence
                .migrate_jsonl(session_id)
                .expect_err("malformed creation identity is refused");
            assert!(matches!(err, SessionError::Corrupt(_)), "{err}");
            assert_eq!(
                std::fs::read(&path).expect("source bytes"),
                bytes,
                "migration changed malformed env layout {session_id}"
            );
        }
    }

    #[test]
    fn invalid_recorded_env_is_refused_before_a_torn_tail_is_truncated() {
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let session_id = "2000-01-01-00-00-00-001";
        let root = LogEntry {
            id: "root".to_string(),
            parent_id: None,
            timestamp: None,
            thread: ThreadKind::Meta,
            agent_id: None,
            entry: LogEntryKind::SystemPrompt { text: "p".into() },
        };
        for thread in [ThreadKind::Main, ThreadKind::Meta] {
            let invalid_env = LogEntry {
                id: "env".to_string(),
                parent_id: Some("root".to_string()),
                timestamp: None,
                thread,
                agent_id: None,
                entry: LogEntryKind::EnvChange {
                    env: env_map(&[("", "value")]),
                },
            };
            // A repairable torn tail: complete canonical envelope anchors, then
            // parser EOF inside the payload. Only the earlier invalid env entry
            // must keep migration from mutating it.
            let bytes = format!(
            "{}\n{}\n{{\"id\":\"torn\",\"parent_id\":\"env\",\"timestamp\":null,\"thread\":\"user\",\"type\":\"message\",\"message\":{{\"ro",
            serde_json::to_string(&root).expect("root"),
            serde_json::to_string(&invalid_env).expect("env")
        )
        .into_bytes();
            let path = crate::legacy::session_path(&persistence, session_id);
            std::fs::write(&path, &bytes).expect("write invalid identity and torn tail");

            let err = persistence
                .migrate_jsonl(session_id)
                .expect_err("invalid identity wins over tail repair");
            assert!(
                err.to_string().contains("environment key \"\" is empty"),
                "{err}"
            );
            assert_eq!(
                std::fs::read(&path).expect("source bytes"),
                bytes,
                "tail repair ran before identity validation"
            );
        }
    }

    fn test_goal() -> GoalRecord {
        GoalRecord {
            id: "goal-1".into(),
            objective: "Implement the requested feature".into(),
            status: aj_agent::goal::GoalStatus::Active,
            token_budget: Some(10_000),
        }
    }

    #[test]
    fn goals_inherit_at_the_fork_point_and_round_trip_with_clears() {
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let mut log = SessionLog::create(&persistence).expect("create");
        let root = log.set_system_prompt("p".into()).expect("root");
        assert_eq!(log.all().goal_at(&root.id), None);
        let original = test_goal();
        let seed = log
            .append(
                AgentId::Main,
                LogEntryKind::GoalChange {
                    goal: Some(original.clone()),
                },
            )
            .expect("goal");
        assert_eq!(log.all().parent_of(&seed.id), Some(&root.id));
        assert_eq!(log.head(), Some(&seed.id));
        assert!(
            log.is_durable(),
            "a submitted goal must survive before the first inference"
        );
        let saved = SessionLog::resume(&persistence, log.session_id()).expect("saved goal");
        assert_eq!(saved.all().goal_at(&seed.id), Some(original.clone()));
        let common = say(&mut log, "common").expect("publish");
        let edited_goal = GoalRecord {
            status: aj_agent::goal::GoalStatus::Paused,
            token_budget: None,
            ..original.clone()
        };
        let edited = log
            .append(
                AgentId::Main,
                LogEntryKind::GoalChange {
                    goal: Some(edited_goal.clone()),
                },
            )
            .expect("edit");
        let branch = log
            .fork_branch(
                &common.id,
                vec![LogEntryKind::Message {
                    message: user_text("sibling"),
                }],
                None,
            )
            .unwrap();
        let mut branch = log.bind_branch(branch).unwrap();
        let sibling = branch.head().cloned().unwrap();
        assert_eq!(branch.all().goal_at(&sibling), Some(original.clone()));
        let cleared = branch
            .append(AgentId::Main, LogEntryKind::GoalChange { goal: None })
            .expect("clear");
        assert_eq!(branch.all().parent_of(&cleared.id), Some(&sibling));
        assert_eq!(branch.all().goal_at(&cleared.id), None);
        assert_eq!(branch.all().goal_at(&edited.id), Some(edited_goal.clone()));
        let resumed = SessionLog::resume(&persistence, log.session_id()).expect("resume");
        assert_eq!(resumed.head(), Some(&edited.id));
        for (head, expected) in [
            (&root.id, None),
            (&common.id, Some(original.clone())),
            (&sibling, Some(original)),
            (&edited.id, Some(edited_goal)),
            (&cleared.id, None),
        ] {
            assert_eq!(resumed.all().goal_at(head), expected);
        }
    }

    #[test]
    fn goal_metadata_survives_compaction_without_entering_messages() {
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let mut log = SessionLog::create(&persistence).expect("create");
        log.set_system_prompt("p".into()).expect("root");
        let goal = test_goal();
        let seed = log
            .append(
                AgentId::Main,
                LogEntryKind::GoalChange {
                    goal: Some(goal.clone()),
                },
            )
            .expect("goal");
        let conv = log.all().linearize(&seed.id, AgentId::Main);
        assert!(conv.messages(TaskNotification::as_stored).is_empty());
        assert!(conv.agent_messages().is_empty());
        say(&mut log, "summarized").expect("prefix");
        let tail = say(&mut log, "retained").expect("tail");
        let compacted = log
            .append_compaction(
                AgentId::Main,
                "summary".into(),
                tail.id,
                vec![],
                1000,
                None,
                None,
                aj_models::types::Usage::default(),
            )
            .expect("compact");
        let resumed = SessionLog::resume(&persistence, log.session_id()).expect("resume");
        let conv = resumed.all().linearize(&compacted.id, AgentId::Main);
        assert_eq!(
            conv.messages(TaskNotification::as_stored).len(),
            2,
            "only summary and retained message"
        );
        assert_eq!(resumed.all().goal_at(&compacted.id), Some(goal));
    }

    /// A goal's usage is summed from what is stored while its last record
    /// said active (see [`GoalUsage`]): the responses and compactions of
    /// the branch and its sub-agent's run, failed ones included, and the
    /// time between the entries, but for the time an agent waited for the
    /// user. An earlier goal, a paused stretch and what follows the
    /// completion are outside it.
    #[test]
    fn goal_usage_sums_what_is_stored_while_the_goal_is_active() {
        use aj_models::types::{StopReason, Usage};
        let dir = fresh_sessions_dir();
        let live = ProjectSessions::new(dir.path().join("live"));
        let mut log = SessionLog::create(&live).expect("create");
        let record = |log: &mut SessionLog, id: &str, status| {
            let goal = Some(GoalRecord {
                id: id.into(),
                status,
                ..test_goal()
            });
            log.append(AgentId::Main, LogEntryKind::GoalChange { goal })
                .expect("goal record");
        };
        let response = |spent: u64, stop_reason| {
            AgentMessage::wire(Message::Assistant(AssistantMessage {
                usage: Usage {
                    input: spent - 2,
                    cache_write: 1,
                    output: 1,
                    cache_read: 100,
                    ..Usage::default()
                },
                stop_reason,
                ..AssistantMessage::empty()
            }))
        };
        let said = |log: &mut SessionLog, agent, spent| {
            log.append(agent, message_entry(response(spent, StopReason::Stop)))
                .expect("response")
                .id
        };
        // Each entry with the second it is stored at.
        let mut seconds = Vec::new();
        let mut at = |second: i64| seconds.push(second);

        log.set_system_prompt("p".into()).expect("root");
        at(0);
        say(&mut log, "start").expect("prompt");
        at(0);
        record(&mut log, "earlier", GoalStatus::Active);
        at(1);
        said(&mut log, AgentId::Main, 1000);
        at(5);
        record(&mut log, "g", GoalStatus::Active);
        at(10);
        // 5 tokens, and 10 seconds since the record.
        let first = said(&mut log, AgentId::Main, 5);
        at(20);
        log.append_subagent_spawn(
            1,
            first,
            "task",
            "agent",
            None,
            false,
            &spawn_settings(),
            false,
        )
        .expect("spawn");
        at(22);
        // 8 tokens of the sub-agent, 8 seconds after its spawn, which the
        // main agent's call took 2 seconds to store.
        said(&mut log, AgentId::Sub(1), 8);
        at(30);
        // The agents waited for this message. The context a host stores
        // ahead of it does not hide that.
        log.append(
            AgentId::Main,
            message_entry(AgentMessage::internal_context("goal state".into())),
        )
        .expect("context");
        at(1000);
        let kept = say(&mut log, "more").expect("prompt").id;
        at(1000);
        said(&mut log, AgentId::Main, 2);
        at(1010);
        // A script ran for a second, stored what it wrote and returned.
        let writes = [("key".to_string(), serde_json::json!(1))].into();
        log.append(AgentId::Main, LogEntryKind::CodeModeStore { writes })
            .expect("writes");
        at(1011);
        let result = aj_models::types::ToolResultMessage::text("c", "bash", "ok", false);
        log.append(
            AgentId::Main,
            message_entry(AgentMessage::wire(Message::ToolResult(result))),
        )
        .expect("tool result");
        at(1012);
        // A background task ran until its notification woke the agent.
        // The user changed the model meanwhile, which says nothing about
        // whether agents worked.
        let model = LogEntryKind::ModelChange {
            provider: "anthropic".into(),
            model_id: "claude-y".into(),
            context_window: 0,
        };
        log.append(AgentId::Main, model).expect("model change");
        at(2000);
        log.append(
            AgentId::Main,
            message_entry(AgentMessage::internal_context("goal state".into())),
        )
        .expect("context");
        at(3000);
        let notice = aj_agent::tool::TaskNotice {
            owner: AgentId::Main,
            task_id: 1,
            kind: aj_agent::tool::TaskKind::Bash {
                command: "make".into(),
            },
            label: "make".into(),
            status: aj_agent::tool::TaskStatus::Exited(Some(0)),
            body: "done".into(),
        };
        log.append(AgentId::Main, message_entry(notice.to_message()))
            .expect("notification");
        at(3000);
        said(&mut log, AgentId::Main, 3);
        at(3001);
        // The user changed the goal, as an edit does. A record is the
        // user's doing, so the second before it is not counted.
        record(&mut log, "g", GoalStatus::Active);
        at(3002);
        let spent = Usage {
            input: 4,
            ..Usage::default()
        };
        log.append_compaction(
            AgentId::Main,
            "s".into(),
            kept,
            vec![],
            9,
            None,
            None,
            spent,
        )
        .expect("compaction");
        at(3004);
        // A host came back and paused the goal.
        record(&mut log, "g", GoalStatus::Paused);
        at(5000);
        said(&mut log, AgentId::Main, 50);
        at(5010);
        record(&mut log, "g", GoalStatus::Active);
        at(6000);
        log.append(AgentId::Main, message_entry(response(3, StopReason::Error)))
            .expect("failed response");
        at(6004);
        record(&mut log, "g", GoalStatus::Complete);
        at(6005);
        said(&mut log, AgentId::Main, 70);
        at(6010);
        let id = log.session_id().to_owned();
        drop(log);

        // The times are set in an export, which another store imports.
        let exported = live
            .export_jsonl(&id, &dir.path().join("exported"))
            .expect("export");
        let lines = std::fs::read_to_string(&exported).expect("read the export");
        assert_eq!(lines.lines().count(), seconds.len() + 1);
        let start = DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z").unwrap();
        let timed: String = lines.lines().next().unwrap().to_string()
            + "\n"
            + &lines
                .lines()
                .skip(1)
                .zip(&seconds)
                .map(|(line, second)| {
                    let mut entry: serde_json::Value =
                        serde_json::from_str(line).expect("an entry");
                    let at = start + chrono::Duration::seconds(*second);
                    entry["entry"]["timestamp"] = at.to_rfc3339().into();
                    entry.to_string() + "\n"
                })
                .collect::<String>();
        std::fs::write(&exported, timed).expect("write the export");
        let imported = ProjectSessions::new(dir.path().join("imported"));
        imported.import_jsonl(&exported).expect("import");

        let log = SessionLog::resume(&imported, &id).expect("resume");
        let used = log.goal_usage().expect("usage");
        assert_eq!(used.tokens, 5 + 8 + 2 + 3 + 4 + 3);
        let worked = 10 + (2 + 8) + 10 + (1 + 1) + (3000 - 1012) + 1 + (3004 - 3002) + 4;
        assert_eq!(used.time, std::time::Duration::from_secs(worked));
    }

    #[test]
    fn deleted_original_is_only_ancestry_for_an_empty_surviving_fork() {
        use aj_agent::queue::{PendingInput, PendingKind, Waiting};

        let dir = fresh_sessions_dir();
        let store = ProjectSessions::new(dir.path().join("live"));
        let mut log = SessionLog::create(&store).unwrap();
        let id = log.session_id().to_owned();
        let _lock = crate::SessionLock::try_acquire(&store, &id, "test")
            .unwrap()
            .unwrap();
        let shared = say(&mut log, "shared").unwrap();
        let original = log.current_branch_id().unwrap();
        let removed = say(&mut log, "remove").unwrap();
        log.set_turn(AgentId::Main, crate::TurnState::Idle).unwrap();
        let waiting = Waiting::Input(
            PendingKind::FollowUp,
            PendingInput::new(vec![UserContent::text("later")]),
        );
        let fork = log.fork_branch(&shared.id, vec![], Some(waiting)).unwrap();
        drop(log);

        let plan = store.delete(&id, Some(original), None).unwrap();
        store.delete(&id, Some(original), Some(&plan)).unwrap();
        assert_eq!(store.user_threads(&id).unwrap(), Some(vec![fork]));
        assert!(ThreadRead::of_stored_branch(&store, &id, original).is_err());
        assert!(SessionLog::resume_branch(&store, &id, original).is_err());
        let cold = ThreadRead::of_stored(&store, &id).unwrap().read().unwrap();
        assert_eq!(cold.head(), Some(&shared.id));
        assert!(cold.contains(&shared.id));
        assert!(!cold.contains(&removed.id));

        let mut log = SessionLog::resume(&store, &id).unwrap();
        assert_eq!(log.current_branch_id(), Some(fork));
        assert_eq!(log.branch_ids(), vec![fork]);
        assert!(log.bind_branch(original).is_err());
        assert!(!log.waiting(AgentId::Main).is_empty());
        let next = say(&mut log, "retained").unwrap();
        assert!(next.seq > removed.seq);
        let all = log.all();
        assert_eq!(all.parent_of(&next.id), Some(&shared.id));
        assert_eq!(
            all.shown(1, u64::MAX)
                .map(|(seq, _)| seq)
                .collect::<Vec<_>>(),
            [shared.seq, next.seq]
        );
    }

    #[test]
    fn inherited_child_history_does_not_charge_new_spend_to_a_fork() {
        use aj_models::types::Usage;
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().join("live"));
        let mut log = SessionLog::create(&persistence).unwrap();
        log.set_system_prompt("p".into()).unwrap();
        say(&mut log, "start").unwrap();
        let active = test_goal();
        log.append(
            AgentId::Main,
            LogEntryKind::GoalChange {
                goal: Some(active.clone()),
            },
        )
        .unwrap();
        let original = log.current_branch_id().unwrap();
        let parent = log.head().cloned().unwrap();
        log.append_subagent_spawn(
            1,
            parent,
            "task",
            "agent",
            None,
            true,
            &spawn_settings(),
            false,
        )
        .unwrap();
        let response = |text: &str, tokens| LogEntryKind::Message {
            message: AgentMessage::wire(Message::Assistant(AssistantMessage {
                content: vec![AssistantContent::Text(aj_models::types::TextContent {
                    text: text.into(),
                    text_signature: None,
                })],
                usage: Usage {
                    input: tokens,
                    ..Usage::default()
                },
                ..AssistantMessage::empty()
            })),
        };
        log.append(AgentId::Sub(1), response("before fork", 5))
            .unwrap();
        let point = say(&mut log, "fork point").unwrap().id;
        let mut paused = active.clone();
        paused.status = GoalStatus::Paused;
        let fork = log
            .fork_branch(
                &point,
                vec![LogEntryKind::GoalChange { goal: Some(paused) }],
                None,
            )
            .unwrap();
        let before = log.bind_branch(fork).unwrap().goal_usage().unwrap();
        assert_eq!(before.tokens, 5);
        log.bind_branch(original)
            .unwrap()
            .append(AgentId::Sub(1), response("late original child", 13))
            .unwrap();
        let after = log.bind_branch(fork).unwrap().goal_usage().unwrap();
        assert_eq!(after.tokens, before.tokens);
        assert_eq!(after.time, before.time);
        assert_eq!(
            log.bind_branch(original)
                .unwrap()
                .goal_usage()
                .unwrap()
                .tokens,
            18
        );
        let visible = log
            .bind_branch(fork)
            .unwrap()
            .branch(AgentId::Sub(1))
            .unwrap();
        let inherited = serde_json::to_string(&visible.entries_in_order()).unwrap();
        assert!(inherited.contains("before fork"));
        assert!(!inherited.contains("late original child"));

        let mut own = log.bind_branch(fork).unwrap();
        let resumed = own
            .append(
                AgentId::Main,
                LogEntryKind::GoalChange { goal: Some(active) },
            )
            .unwrap()
            .id;
        own.append_subagent_spawn(
            2,
            resumed,
            "fork task",
            "agent",
            None,
            true,
            &spawn_settings(),
            false,
        )
        .unwrap();
        own.append(AgentId::Sub(2), response("own fork child", 3))
            .unwrap();
        assert_eq!(
            own.goal_usage().unwrap().tokens,
            8,
            "owned child spend counts while Main waits"
        );
    }

    #[test]
    fn env_replacements_follow_branches_and_resume_as_the_last_record() {
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let mut log = SessionLog::create(&persistence).expect("create");
        let root = log.set_system_prompt("p".into()).expect("root");
        let original = env_map(&[("KEEP", "old"), ("DROP", "old")]);
        let seed = log
            .append(
                AgentId::Main,
                LogEntryKind::EnvChange {
                    env: original.clone(),
                },
            )
            .expect("seed");
        let all = log.all();
        let entry = all.get(&seed.id).expect("seed entry");
        assert_eq!(entry.thread, ThreadKind::Main);
        assert_eq!(entry.parent_id.as_ref(), Some(&root.id));
        assert_eq!(log.head(), Some(&seed.id));
        let common = say(&mut log, "common").expect("publish");
        let replacement = env_map(&[("KEEP", "new")]);
        log.append(
            AgentId::Main,
            LogEntryKind::EnvChange {
                env: replacement.clone(),
            },
        )
        .expect("replace");
        let edited = log
            .append(
                AgentId::Main,
                LogEntryKind::EnvChange {
                    env: replacement.clone(),
                },
            )
            .expect("repeat");
        assert_eq!(log.state().unwrap().session_env(), Some(&replacement));
        assert!(
            !log.state()
                .unwrap()
                .session_env()
                .unwrap()
                .contains_key("DROP")
        );
        let inherited = log
            .branch_read_at(&common.id)
            .unwrap()
            .unwrap()
            .state_only()
            .read()
            .unwrap();
        assert_eq!(inherited.session_env(), Some(&original));
        let branch = log
            .fork_branch(
                &common.id,
                vec![LogEntryKind::EnvChange {
                    env: BTreeMap::new(),
                }],
                None,
            )
            .unwrap();
        let mut branch = log.bind_branch(branch).unwrap();
        let empty = branch.head().cloned().unwrap();
        assert_eq!(branch.all().parent_of(&empty), Some(&common.id));
        assert_eq!(
            branch.state().unwrap().session_env(),
            Some(&BTreeMap::new())
        );
        let forked = branch
            .append(AgentId::Main, message_entry(user_text("forked")))
            .unwrap();
        let resumed =
            SessionLog::resume(&persistence, log.session_id()).expect("resume trailing edit");
        assert_eq!(resumed.head(), Some(&edited.id));
        assert_eq!(resumed.state().unwrap().session_env(), Some(&replacement));
        for (head, expected) in [
            (&forked.id, Some(BTreeMap::new())),
            (&edited.id, Some(replacement)),
            (&root.id, None),
        ] {
            let state = resumed
                .branch_read_at(head)
                .unwrap()
                .unwrap()
                .state_only()
                .read()
                .unwrap();
            assert_eq!(state.session_env(), expected.as_ref());
        }
    }

    #[test]
    fn legacy_meta_env_is_a_baseline_not_a_branch_override() {
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let mut log = SessionLog::create(&persistence).expect("create");
        let root = log.set_system_prompt("p".into()).expect("root");
        let baseline = env_map(&[("BASE", "value")]);
        log.append_legacy_meta(LogEntryKind::EnvChange {
            env: baseline.clone(),
        })
        .expect("legacy env");
        let common = say(&mut log, "common").expect("publish");
        let original = fingerprint(&log);
        let mut resumed =
            SessionLog::resume(&persistence, log.session_id()).expect("legacy resume");
        assert_eq!(fingerprint(&resumed), original);
        assert_eq!(resumed.state().unwrap().session_env(), Some(&baseline));
        let edited = resumed
            .append(
                AgentId::Main,
                LogEntryKind::EnvChange {
                    env: BTreeMap::new(),
                },
            )
            .expect("override");
        assert_eq!(
            resumed.state().unwrap().session_env(),
            Some(&BTreeMap::new())
        );
        let sibling = resumed
            .fork_branch(
                &common.id,
                vec![LogEntryKind::Message {
                    message: user_text("sibling"),
                }],
                None,
            )
            .unwrap();
        let sibling = resumed.bind_branch(sibling).unwrap();
        assert_eq!(sibling.state().unwrap().session_env(), Some(&baseline));
        let sibling = sibling.head().cloned().unwrap();
        let resumed = SessionLog::resume(&persistence, log.session_id()).expect("mixed resume");
        assert_eq!(resumed.head(), Some(&edited.id));
        assert_eq!(
            resumed.state().unwrap().session_env(),
            Some(&BTreeMap::new())
        );
        let sibling = resumed
            .branch_read_at(&sibling)
            .unwrap()
            .unwrap()
            .state_only()
            .read()
            .unwrap();
        assert_eq!(sibling.session_env(), Some(&baseline));
        let root = resumed
            .branch_read_at(&root.id)
            .unwrap()
            .unwrap()
            .state_only()
            .read()
            .unwrap();
        assert_eq!(root.session_env(), Some(&baseline));
    }

    #[test]
    fn resumed_user_env_duplicates_keep_the_first_state_record() {
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let mut log = SessionLog::create(&persistence).expect("create");
        log.set_system_prompt("p".into()).expect("root");
        say(&mut log, "published").expect("publish");
        let env = log
            .append(
                AgentId::Main,
                LogEntryKind::EnvChange {
                    env: env_map(&[("KEY", "first")]),
                },
            )
            .expect("env");
        let mut duplicate = log.all().get(&env.id).unwrap().clone();
        duplicate.entry = LogEntryKind::EnvChange {
            env: BTreeMap::new(),
        };
        use std::io::Write;
        let (legacy, path) = as_jsonl(&dir, &persistence, log.session_id());
        let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
        writeln!(file, "{}", serde_json::to_string(&duplicate).unwrap()).unwrap();
        legacy.migrate_jsonl(log.session_id()).expect("migrate");
        let resumed = SessionLog::resume(&legacy, log.session_id()).expect("ordinary duplicate");
        assert_eq!(resumed.len(), log.len());
        assert_eq!(
            resumed.state().unwrap().session_env(),
            log.state().unwrap().session_env()
        );
    }

    #[test]
    fn env_extraction_carries_the_seed_past_a_real_compaction_boundary() {
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let expected = env_map(&[("BEADS_ACTOR", "original-actor")]);
        let mut log = SessionLog::create(&persistence).expect("create log");
        log.set_system_prompt("p".into()).expect("set sp");
        let seed = log
            .append(
                AgentId::Main,
                LogEntryKind::EnvChange {
                    env: expected.clone(),
                },
            )
            .expect("append env seed");
        let first_kept = {
            log.append(
                AgentId::Main,
                message_entry(user_text("summarized question")),
            )
            .expect("old user");
            log.append(
                AgentId::Main,
                message_entry(assistant_text("summarized answer")),
            )
            .expect("old assistant");
            log.append(AgentId::Main, message_entry(user_text("retained question")))
                .expect("first retained entry")
        };
        assert!(
            seed.seq < first_kept.seq,
            "env seed {} is not strictly before first_kept_entry_id {}; the fixture measures no compaction carry",
            seed.id,
            first_kept.id,
        );
        log.append_compaction(
            AgentId::Main,
            "SUMMARY".into(),
            first_kept.id,
            Vec::new(),
            1_000,
            None,
            None,
            aj_models::types::Usage::default(),
        )
        .expect("append compaction");

        let head = log
            .latest_leaf(AgentId::Main)
            .expect("post-compaction head");
        assert!(
            log.all().contains(&head),
            "compaction did not produce a real head"
        );
        assert_eq!(
            log.state().unwrap().session_env(),
            Some(&expected),
            "compaction hid the ancestral environment"
        );
        let resumed =
            SessionLog::resume(&persistence, log.session_id()).expect("resume compaction");
        assert_eq!(resumed.state().unwrap().session_env(), Some(&expected));
    }

    #[test]
    fn env_seed_is_shared_by_a_branch_forked_after_it() {
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let expected = env_map(&[("BEADS_ACTOR", "original-actor")]);
        let mut log = SessionLog::create(&persistence).expect("create log");
        log.set_system_prompt("p".into()).expect("set sp");
        let seed = log
            .append(
                AgentId::Main,
                LogEntryKind::EnvChange {
                    env: expected.clone(),
                },
            )
            .expect("append env seed");
        let common = log
            .append(AgentId::Main, message_entry(user_text("common root")))
            .expect("common");
        assert!(
            seed.seq < common.seq,
            "the branch point does not follow the env seed"
        );
        let original_tail = log
            .append(
                AgentId::Main,
                message_entry(assistant_text("original tail")),
            )
            .expect("original")
            .id;

        let branch = log
            .fork_branch(
                &common.id,
                vec![LogEntryKind::Message {
                    message: user_text("other branch"),
                }],
                None,
            )
            .unwrap();
        let log = log.bind_branch(branch).unwrap();
        let branch_head = log.head().cloned().unwrap();
        assert_ne!(branch_head, original_tail, "the fixture did not fork");
        assert_eq!(
            log.all().parent_of(&original_tail),
            Some(&common.id),
            "the original tail does not descend from the fork point"
        );
        assert_eq!(
            log.all().parent_of(&branch_head),
            Some(&common.id),
            "the new tail extended the original branch instead of forming a sibling"
        );
        assert_eq!(
            log.head(),
            Some(&branch_head),
            "the new branch is not active"
        );
        assert_eq!(
            log.state().unwrap().session_env(),
            Some(&expected),
            "a branch lost its ancestral seed"
        );
    }

    #[test]
    fn account_pins_and_resets_round_trip_independently() {
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let mut log = SessionLog::create(&persistence).expect("create");
        let root = log.set_system_prompt("p".into()).expect("root");
        let mut checkpoints = vec![(root.id, BTreeMap::new())];
        for (provider, account, expected) in [
            (
                "anthropic",
                Some(" Work 界 "),
                vec![("anthropic", " Work 界 ")],
            ),
            (
                "openai",
                Some(""),
                vec![("anthropic", " Work 界 "), ("openai", "")],
            ),
            (
                "anthropic",
                Some("personal"),
                vec![("anthropic", "personal"), ("openai", "")],
            ),
            ("anthropic", None, vec![("openai", "")]),
            ("anthropic", None, vec![("openai", "")]),
            ("openai", None, vec![]),
        ] {
            let previous_head = log
                .head()
                .cloned()
                .or_else(|| log.system_prompt_id().cloned());
            let at = log
                .append(
                    AgentId::Main,
                    LogEntryKind::AccountChange {
                        provider: provider.to_string(),
                        account: account.map(str::to_string),
                    },
                )
                .expect("account change");
            assert_eq!(log.head(), Some(&at.id));
            assert_eq!(log.all().parent_of(&at.id), previous_head.as_ref());
            assert_eq!(log.last_seq(), at.seq);
            let all = log.all();
            let entry = all.entries_in_order().pop().expect("appended entry");
            assert_eq!(entry.thread, ThreadKind::Main);
            assert_eq!(entry.agent_id, None);
            let json = serde_json::to_value(entry).expect("serialize account change");
            assert_eq!(json["type"], "account_change");
            assert_eq!(json["provider"], provider);
            assert_eq!(json["account"], serde_json::json!(account));
            checkpoints.push((
                at.id,
                expected
                    .into_iter()
                    .map(|(p, a)| (p.into(), a.into()))
                    .collect(),
            ));
        }
        assert!(
            !log.path().exists(),
            "account choices are ordinary buffered state"
        );
        let tip = say(&mut log, "publish choices").expect("message");
        let resumed = SessionLog::resume(&persistence, log.session_id()).expect("resume");
        for reader in [&log, &resumed] {
            for (head, expected) in &checkpoints {
                let branch = reader.all().linearize(head, AgentId::Main);
                assert_eq!(&branch.settings().accounts, expected);
                assert!(
                    branch.messages(TaskNotification::as_stored).is_empty(),
                    "account state is not model input"
                );
            }
            assert_eq!(
                reader
                    .all()
                    .linearize(&tip.id, AgentId::Main)
                    .message_count(),
                1
            );
        }
    }

    #[test]
    fn account_settings_follow_the_selected_branch_on_resume() {
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let mut log = SessionLog::create(&persistence).expect("create");
        log.set_system_prompt("p".into()).expect("root");
        let legacy = say(&mut log, "no account history").expect("legacy message");
        log.append(
            AgentId::Main,
            LogEntryKind::AccountChange {
                provider: "anthropic".into(),
                account: Some("work".into()),
            },
        )
        .expect("pin");
        log.append(
            AgentId::Main,
            LogEntryKind::AccountChange {
                provider: "openai".into(),
                account: Some("shared".into()),
            },
        )
        .expect("other provider");
        let fork = say(&mut log, "fork here").expect("fork point");
        log.append(
            AgentId::Main,
            LogEntryKind::AccountChange {
                provider: "anthropic".into(),
                account: None,
            },
        )
        .expect("reset");
        let reset_tip = say(&mut log, "default branch").expect("reset branch");
        let branch = log
            .fork_branch(
                &fork.id,
                vec![LogEntryKind::AccountChange {
                    provider: "anthropic".into(),
                    account: Some("".into()),
                }],
                None,
            )
            .unwrap();
        let mut branch = log.bind_branch(branch).unwrap();
        let unnamed = branch.head().cloned().unwrap();
        assert_eq!(branch.all().parent_of(&unnamed), Some(&fork.id));
        let unnamed_tip = branch
            .append(AgentId::Main, message_entry(user_text("unnamed branch")))
            .expect("unnamed branch");
        branch
            .append_compaction(
                AgentId::Main,
                "summary".into(),
                unnamed_tip.id,
                Vec::new(),
                100,
                None,
                None,
                aj_models::types::Usage::default(),
            )
            .expect("compact branch");
        let session_id = branch.session_id().to_string();
        let active_tip = branch.head().cloned().expect("active tip");
        drop(log);

        let resumed = SessionLog::resume(&persistence, &session_id).expect("resume");
        assert_eq!(resumed.head(), Some(&reset_tip.id));
        for (head, expected) in [
            (active_tip, vec![("anthropic", ""), ("openai", "shared")]),
            (reset_tip.id, vec![("openai", "shared")]),
            (fork.id, vec![("anthropic", "work"), ("openai", "shared")]),
            (legacy.id, vec![]),
        ] {
            let settings = resumed
                .branch_read_at(&head)
                .expect("plan branch")
                .expect("historical branch")
                .read()
                .expect("read branch")
                .linearize(&head, AgentId::Main)
                .settings();
            assert_eq!(
                settings.accounts,
                expected
                    .into_iter()
                    .map(|(p, a)| (p.into(), a.into()))
                    .collect()
            );
        }
    }

    #[test]
    fn settings_entries_in_linearize_but_skipped_by_messages() {
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let mut log = SessionLog::create(&persistence).expect("create log");
        log.set_system_prompt("p".into()).expect("set sp");
        log.append(
            AgentId::Main,
            LogEntryKind::ModelChange {
                provider: "anthropic".into(),
                model_id: "claude-x".into(),
                context_window: 0,
            },
        )
        .expect("model change");
        {
            log.append(AgentId::Main, message_entry(user_text("hi")))
                .expect("user msg");
        }

        let head = log.latest_leaf(AgentId::Main).expect("head");
        let convo = log.all().linearize(&head, AgentId::Main);
        assert_eq!(convo.entries().len(), 2);
        assert!(matches!(
            convo.entries()[0].entry,
            LogEntryKind::ModelChange { .. }
        ));
        assert_eq!(convo.message_count(), 1);
        assert_eq!(convo.messages(TaskNotification::as_stored).len(), 1);
    }

    #[test]
    fn settings_last_wins_per_axis() {
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let mut log = SessionLog::create(&persistence).expect("create log");
        log.set_system_prompt("p".into()).expect("set sp");
        log.append(
            AgentId::Main,
            LogEntryKind::ModelChange {
                provider: "anthropic".into(),
                model_id: "claude-x".into(),
                context_window: 0,
            },
        )
        .expect("mc1");
        log.append(
            AgentId::Main,
            LogEntryKind::ThinkingChange {
                level: "low".into(),
            },
        )
        .expect("tc1");
        log.append(
            AgentId::Main,
            LogEntryKind::SpeedChange {
                speed: "standard".into(),
            },
        )
        .expect("sc1");
        log.append(
            AgentId::Main,
            LogEntryKind::ModelChange {
                provider: "openai".into(),
                model_id: "gpt-y".into(),
                context_window: 0,
            },
        )
        .expect("mc2");
        log.append(
            AgentId::Main,
            LogEntryKind::ThinkingChange {
                level: "off".into(),
            },
        )
        .expect("tc2");
        log.append(
            AgentId::Main,
            LogEntryKind::SpeedChange {
                speed: "fast".into(),
            },
        )
        .expect("sc2");
        log.append(
            AgentId::Main,
            LogEntryKind::VerbosityChange {
                verbosity: "default".into(),
            },
        )
        .expect("vc1");
        log.append(
            AgentId::Main,
            LogEntryKind::VerbosityChange {
                verbosity: "high".into(),
            },
        )
        .expect("vc2");

        let head = log.latest_leaf(AgentId::Main).expect("head");
        let settings = log.all().linearize(&head, AgentId::Main).settings();
        assert_eq!(
            settings.model,
            Some(("openai".to_string(), "gpt-y".to_string()))
        );
        // "off" was explicitly recorded — distinct from None.
        assert_eq!(settings.thinking.as_deref(), Some("off"));
        assert_eq!(settings.speed.as_deref(), Some("fast"));
        assert_eq!(settings.verbosity.as_deref(), Some("high"));
    }

    /// The model of a branch is the one its latest model change or
    /// assistant message names, whichever comes last.
    #[test]
    fn settings_model_is_the_latest_of_model_change_and_assistant_message() {
        enum Step {
            User,
            Assistant(&'static str, &'static str),
            ModelChange(&'static str, &'static str),
        }
        use Step::{Assistant, ModelChange, User};
        let cases: [(&str, &[Step], (&str, &str)); 3] = [
            (
                "with no model change the latest assistant message decides",
                &[
                    User,
                    Assistant("anthropic", "claude-a"),
                    User,
                    Assistant("openai", "gpt-b"),
                ],
                ("openai", "gpt-b"),
            ),
            (
                "a model change after an assistant message wins",
                &[
                    User,
                    Assistant("anthropic", "claude-a"),
                    ModelChange("openai", "gpt-b"),
                ],
                ("openai", "gpt-b"),
            ),
            (
                "an assistant message after a model change wins",
                &[
                    ModelChange("openai", "gpt-b"),
                    User,
                    Assistant("anthropic", "claude-a"),
                ],
                ("anthropic", "claude-a"),
            ),
        ];
        for (case, steps, (provider, model_id)) in cases {
            let dir = fresh_sessions_dir();
            let persistence = ProjectSessions::new(dir.path().to_path_buf());
            let mut log = SessionLog::create(&persistence).expect("create log");
            log.set_system_prompt("p".into()).expect("set sp");
            for step in steps {
                match step {
                    User => {
                        log.append(AgentId::Main, message_entry(user_text("hi")))
                            .expect("user");
                    }
                    Assistant(provider, model_id) => {
                        log.append(
                            AgentId::Main,
                            message_entry(assistant_from(provider, model_id)),
                        )
                        .expect("assistant");
                    }
                    ModelChange(provider, model_id) => {
                        let change = LogEntryKind::ModelChange {
                            provider: (*provider).into(),
                            model_id: (*model_id).into(),
                            context_window: 0,
                        };
                        log.append(AgentId::Main, change).expect("model change");
                    }
                }
            }

            let head = log.latest_leaf(AgentId::Main).expect("head");
            let settings = log.all().linearize(&head, AgentId::Main).settings();
            assert_eq!(
                settings.model,
                Some((provider.to_string(), model_id.to_string())),
                "{case}"
            );
            // An assistant message stands in for the model only.
            assert_eq!(settings.thinking, None, "{case}");
            assert_eq!(settings.speed, None, "{case}");
        }
    }

    #[test]
    fn subagent_settings_entries_excluded_from_user_linearize() {
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let mut log = SessionLog::create(&persistence).expect("create log");
        log.set_system_prompt("p".into()).expect("set sp");
        let user_id = log
            .append(AgentId::Main, message_entry(user_text("hi")))
            .expect("u")
            .id;
        let sub_id = {
            log.start_run(1, user_id, message_entry(user_text("subtask")))
                .expect("sub prompt")
                .id
        };
        log.append(
            AgentId::Sub(1),
            LogEntryKind::ModelChange {
                provider: "openai".into(),
                model_id: "gpt-sub".into(),
                context_window: 0,
            },
        )
        .expect("sub mc");
        log.append(
            AgentId::Sub(1),
            LogEntryKind::ThinkingChange {
                level: "low".into(),
            },
        )
        .expect("sub tc");

        // Sub-agent thread sees its own settings.
        let sub_head = log.latest_leaf(AgentId::Sub(1)).expect("sub head");
        let sub_settings = log.all().linearize(&sub_head, AgentId::Sub(1)).settings();
        assert_eq!(
            sub_settings.model,
            Some(("openai".to_string(), "gpt-sub".to_string()))
        );
        assert_eq!(sub_settings.thinking.as_deref(), Some("low"));
        let _ = sub_id;

        // The main-thread scan does not.
        let user_head = log.latest_leaf(AgentId::Main).expect("user head");
        let user_settings = log.all().linearize(&user_head, AgentId::Main).settings();
        assert_eq!(user_settings.model, None);
        assert_eq!(user_settings.thinking, None);
    }

    #[test]
    fn append_settings_anchors_to_system_prompt_root_and_chains() {
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let mut log = SessionLog::create(&persistence).expect("create log");
        let sp_id = log.set_system_prompt("p".into()).expect("set sp").id;

        let mc_id = log
            .append(
                AgentId::Main,
                LogEntryKind::ModelChange {
                    provider: "anthropic".into(),
                    model_id: "claude-x".into(),
                    context_window: 0,
                },
            )
            .expect("model change")
            .id;
        let all = log.all();
        let mc_entry = all.get(&mc_id).expect("entry exists");
        assert_eq!(mc_entry.parent_id.as_ref(), Some(&sp_id));
        assert!(matches!(mc_entry.thread, ThreadKind::Main));
        assert!(mc_entry.agent_id.is_none());

        // The next message chains onto the settings entry.
        let user_id = {
            let head = log.latest_leaf(AgentId::Main);
            assert_eq!(head.as_ref(), Some(&mc_id));
            log.append(AgentId::Main, message_entry(user_text("hi")))
                .expect("user msg")
                .id
        };
        let all = log.all();
        let user_entry = all.get(&user_id).expect("entry exists");
        assert_eq!(user_entry.parent_id.as_ref(), Some(&mc_id));
    }

    fn spawn_settings() -> aj_agent::events::AgentSettings {
        aj_agent::events::AgentSettings {
            context_window: 0,
            provider: "anthropic".to_string(),
            model_id: "claude-x".to_string(),
            thinking: "high".to_string(),
            thinking_display: String::new(),
            speed: "fast".to_string(),
            verbosity: "high".to_string(),
        }
    }

    #[test]
    fn subagent_spawn_round_trips_through_resume() {
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let session_id = {
            let mut log = SessionLog::create(&persistence).expect("create log");
            log.set_system_prompt("p".into()).expect("set sp");
            let user_id = log
                .append(AgentId::Main, message_entry(user_text("hi")))
                .expect("u")
                .id;
            log.append_subagent_spawn(
                1,
                user_id,
                "subtask",
                "agent",
                None,
                true,
                &spawn_settings(),
                false,
            )
            .expect("spawn entry");
            {
                assert!(
                    log.latest_leaf(AgentId::Sub(1)).is_some(),
                    "spawn has a thread"
                );
                log.append(AgentId::Sub(1), message_entry(user_text("subtask")))
                    .expect("sub prompt");
            }
            log.session_id().to_string()
        };

        let resumed = SessionLog::resume(&persistence, &session_id).expect("resume");
        let sub_head = resumed.latest_leaf(AgentId::Sub(1)).expect("sub leaf");
        let convo = resumed.all().linearize(&sub_head, AgentId::Sub(1));
        match &convo.entries()[0].entry {
            LogEntryKind::SubAgentSpawn {
                task,
                background,
                settings,
                ..
            } => {
                assert_eq!(task, "subtask");
                assert!(*background, "background mode round-trips through resume");
                assert_eq!(*settings, spawn_settings());
            }
            other => panic!("expected SubAgentSpawn, got {other:?}"),
        }
    }

    #[test]
    fn subagent_spawn_is_not_punctuation() {
        // Spawn entries buffer like the other meta entries: they
        // must not materialize the log file on their own.
        let spawn = LogEntryKind::SubAgentSpawn {
            inherit_context: false,
            task: "t".to_string(),
            tool_name: "agent".into(),
            call_id: None,
            background: false,
            settings: spawn_settings(),
        };
        assert!(!spawn.is_work());
    }

    #[test]
    fn subagent_spawn_snapshot_feeds_settings() {
        // settings() on a sub-agent linearize picks up all three
        // axes from the spawn snapshot.
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let mut log = SessionLog::create(&persistence).expect("create log");
        log.set_system_prompt("p".into()).expect("set sp");
        let user_id = log
            .append(AgentId::Main, message_entry(user_text("hi")))
            .expect("u")
            .id;
        log.append_subagent_spawn(
            1,
            user_id,
            "subtask",
            "agent",
            None,
            false,
            &spawn_settings(),
            false,
        )
        .expect("spawn entry");

        let sub_head = log.latest_leaf(AgentId::Sub(1)).expect("sub leaf");
        let settings = log.all().linearize(&sub_head, AgentId::Sub(1)).settings();
        assert_eq!(
            settings.model,
            Some(("anthropic".to_string(), "claude-x".to_string()))
        );
        assert_eq!(settings.thinking.as_deref(), Some("high"));
        assert_eq!(settings.speed.as_deref(), Some("fast"));

        // The main-thread scan does not see the spawn snapshot.
        let user_head = log.latest_leaf(AgentId::Main).expect("user head");
        let user_settings = log.all().linearize(&user_head, AgentId::Main).settings();
        assert_eq!(user_settings.model, None);
    }

    #[test]
    fn assistant_and_tool_result_count_toward_messages() {
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let mut log = SessionLog::create(&persistence).expect("create log");
        log.set_system_prompt("p".into()).expect("set sp");
        {
            log.append(AgentId::Main, message_entry(user_text("hi")))
                .expect("u");
            log.append(AgentId::Main, message_entry(assistant_text("hello")))
                .expect("a");
            log.append(
                AgentId::Main,
                message_entry(tool_result("tu-1", "ping", "ok")),
            )
            .expect("tr");
        }
        let head = log.latest_leaf(AgentId::Main).expect("head exists");
        let convo = log.all().linearize(&head, AgentId::Main);
        assert_eq!(convo.message_count(), 3);
    }

    #[test]
    fn append_compaction_flushes_and_round_trips() {
        // A `Compaction` entry stores the session: appending it must
        // commit at once and survive a resume with all its fields
        // intact.
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());

        let (session_id, first_kept, retained_user) = {
            let mut log = SessionLog::create(&persistence).expect("create log");
            log.set_system_prompt("p".into()).expect("set sp");

            let (first_kept, retained_user) = {
                let retained = log
                    .append(AgentId::Main, message_entry(user_text("one")))
                    .expect("u1")
                    .id;
                log.append(AgentId::Main, message_entry(assistant_text("a1")))
                    .expect("a1");
                (
                    log.append(AgentId::Main, message_entry(user_text("two")))
                        .expect("u2")
                        .id,
                    retained,
                )
            };

            let details = crate::compaction::CompactionDetails {
                read_files: vec!["/tmp/a".into()],
                modified_files: vec!["/tmp/b".into()],
            };
            let mut usage = aj_models::types::Usage {
                input: 40_000,
                output: 900,
                cache_read: 1_000,
                cache_write: 200,
                total_tokens: 42_100,
                ..Default::default()
            };
            usage.cost.total = 0.25;
            log.append_compaction(
                AgentId::Main,
                "the summary".into(),
                first_kept.clone(),
                vec![retained_user.clone()],
                1234,
                Some(321),
                Some(details),
                usage,
            )
            .expect("append compaction");

            assert!(
                stored(&persistence, &log),
                "compaction is punctuation; it is stored right after append"
            );

            let records = persistence.read_entries(log.session_id()).unwrap();
            let checkpoint = serde_json::to_value(records.last().unwrap()).unwrap();
            assert_eq!(
                checkpoint["retained_user_entry_ids"],
                serde_json::json!([retained_user])
            );
            (log.session_id().to_string(), first_kept, retained_user)
        };

        let resumed = SessionLog::resume(&persistence, &session_id).expect("resume");
        let head = resumed.latest_leaf(AgentId::Main).expect("head");
        let convo = resumed.all().linearize(&head, AgentId::Main);
        let last = convo.entries().last().expect("entries present");
        match &last.entry {
            LogEntryKind::Compaction {
                summary,
                first_kept_entry_id,
                retained_user_entry_ids,
                tokens_before,
                tokens_after,
                details,
                usage,
            } => {
                assert_eq!(summary, "the summary");
                assert_eq!(first_kept_entry_id, &first_kept);
                assert_eq!(retained_user_entry_ids, &[retained_user]);
                assert_eq!(*tokens_before, 1234);
                assert_eq!(*tokens_after, Some(321));
                // The durability edge: the summarizer's spend has no
                // other entry, so a field that does not survive the
                // round trip loses it outright.
                assert_eq!(usage.total_tokens, 42_100);
                assert!((usage.cost.total - 0.25).abs() < 1e-9);
                let details = details.as_ref().expect("details present");
                assert_eq!(details.read_files, vec!["/tmp/a".to_string()]);
                assert_eq!(details.modified_files, vec!["/tmp/b".to_string()]);
            }
            other => panic!("expected Compaction, got {other:?}"),
        }
    }

    #[test]
    fn append_compaction_rejects_unknown_first_kept_id() {
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let mut log = SessionLog::create(&persistence).expect("create log");
        log.set_system_prompt("p".into()).expect("set sp");
        {
            log.append(AgentId::Main, message_entry(user_text("hi")))
                .expect("u");
        }
        let err = log
            .append_compaction(
                AgentId::Main,
                "s".into(),
                uuid::Uuid::now_v7().to_string(),
                Vec::new(),
                0,
                None,
                None,
                aj_models::types::Usage::default(),
            )
            .expect_err("must reject unknown first_kept id");
        assert!(matches!(err, SessionError::InvalidAppend(_)));
    }

    #[test]
    fn child_compaction_cannot_cut_into_later_parent_work() {
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let mut log = SessionLog::create(&persistence).unwrap();
        let endpoint = log
            .append(AgentId::Main, message_entry(user_text("parent context")))
            .unwrap()
            .id;
        log.append_subagent_spawn(
            1,
            endpoint.clone(),
            "task",
            "agent",
            None,
            false,
            &spawn_settings(),
            true,
        )
        .unwrap();
        let later = log
            .append(AgentId::Main, message_entry(user_text("later parent work")))
            .unwrap()
            .id;
        let before = fingerprint(&log);
        let checkpoint = |log: &mut SessionLog, cut| {
            log.append_compaction(
                AgentId::Sub(1),
                "summary".into(),
                cut,
                vec![],
                0,
                None,
                None,
                Default::default(),
            )
        };
        assert!(matches!(
            checkpoint(&mut log, later),
            Err(SessionError::InvalidAppend(_))
        ));
        assert_eq!(fingerprint(&log), before);
        checkpoint(&mut log, endpoint).unwrap();
    }

    #[test]
    fn retained_compaction_users_cannot_cross_branches_or_duplicate_the_tail() {
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let mut log = SessionLog::create(&persistence).unwrap();
        log.set_system_prompt("p".into()).unwrap();
        let (original, assistant, kept) = {
            let original = log
                .append(AgentId::Main, message_entry(user_text("ORIGINAL")))
                .unwrap()
                .id;
            let assistant = log
                .append(AgentId::Main, message_entry(assistant_text("WORK")))
                .unwrap()
                .id;
            let kept = log
                .append(AgentId::Main, message_entry(user_text("TAIL")))
                .unwrap()
                .id;
            (original, assistant, kept)
        };
        let sibling = log
            .fork_branch(
                &assistant,
                vec![LogEntryKind::Message {
                    message: user_text("SIBLING"),
                }],
                None,
            )
            .unwrap();
        let sibling = log.bind_branch(sibling).unwrap().head().cloned().unwrap();
        let before = fingerprint(&log);
        for ids in [
            vec![uuid::Uuid::now_v7().to_string()],
            vec![assistant.clone()],
            vec![kept.clone()],
            vec![sibling.clone()],
            vec![original.clone(), original.clone()],
        ] {
            assert!(matches!(
                log.append_compaction(
                    AgentId::Main,
                    "SUMMARY".into(),
                    kept.clone(),
                    ids,
                    0,
                    None,
                    None,
                    aj_models::types::Usage::default(),
                ),
                Err(SessionError::InvalidAppend(_))
            ));
            assert_eq!(log.head(), Some(&kept));
            assert_eq!(fingerprint(&log), before);
        }

        // A malformed selection cannot escape the prefix or duplicate messages.
        let checkpoint = log
            .append(
                AgentId::Main,
                LogEntryKind::Compaction {
                    tokens_after: None,
                    summary: "SUMMARY".into(),
                    first_kept_entry_id: kept.clone(),
                    retained_user_entry_ids: vec![
                        original.clone(),
                        original,
                        assistant,
                        sibling,
                        kept,
                        uuid::Uuid::now_v7().to_string(),
                    ],
                    tokens_before: 0,
                    details: None,
                    usage: Default::default(),
                },
            )
            .unwrap();
        let messages = log
            .all()
            .linearize(&checkpoint.id, AgentId::Main)
            .agent_messages();
        let json = serde_json::to_string(&messages).unwrap();
        assert_eq!(json.matches("ORIGINAL").count(), 1);
        assert_eq!(json.matches("TAIL").count(), 1);
        assert!(!json.contains("SIBLING") && !json.contains("WORK"));
    }

    #[test]
    fn agent_messages_drops_prefix_and_prepends_summary_after_compaction() {
        // Projection after a compaction: the summarized prefix is gone,
        // replaced by one synthetic wrapped-summary message, and the
        // retained tail (from `first_kept_entry_id` on) is verbatim.
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let mut log = SessionLog::create(&persistence).expect("create log");
        log.set_system_prompt("p".into()).expect("set sp");

        let kept_user = {
            log.append(AgentId::Main, message_entry(user_text("old one")))
                .expect("u1");
            log.append(AgentId::Main, message_entry(assistant_text("old reply")))
                .expect("a1");
            let kept = log
                .append(AgentId::Main, message_entry(user_text("kept question")))
                .expect("u2");
            log.append(AgentId::Main, message_entry(assistant_text("kept reply")))
                .expect("a2");
            kept.id
        };

        log.append_compaction(
            AgentId::Main,
            "SUMMARY".into(),
            kept_user,
            Vec::new(),
            999,
            None,
            None,
            aj_models::types::Usage::default(),
        )
        .expect("compaction");

        let head = log.latest_leaf(AgentId::Main).expect("head");
        let convo = log.all().linearize(&head, AgentId::Main);
        let messages = convo.messages(TaskNotification::as_stored);

        // Synthetic summary + the two retained messages.
        assert_eq!(messages.len(), 3, "got: {messages:#?}");
        match &messages[0] {
            Message::User(u) => match &u.content[0] {
                UserContent::Text(t) => {
                    assert!(
                        t.text
                            .starts_with(crate::compaction::COMPACTION_SUMMARY_PREFIX)
                    );
                    assert!(t.text.contains("SUMMARY"));
                }
                other => panic!("expected text, got {other:?}"),
            },
            other => panic!("expected synthetic summary user message, got {other:?}"),
        }
        match &messages[1] {
            Message::User(u) => match &u.content[0] {
                UserContent::Text(t) => assert_eq!(t.text, "kept question"),
                other => panic!("expected text, got {other:?}"),
            },
            other => panic!("expected kept user message, got {other:?}"),
        }
        match &messages[2] {
            Message::Assistant(a) => match &a.content[0] {
                AssistantContent::Text(t) => assert_eq!(t.text, "kept reply"),
                other => panic!("expected text, got {other:?}"),
            },
            other => panic!("expected kept assistant message, got {other:?}"),
        }
    }

    #[test]
    fn compaction_projection_expands_retained_text_details() {
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let mut log = SessionLog::create(&persistence).expect("create log");
        log.set_system_prompt("p".into()).expect("set sp");

        let content = "retained model-facing result\n".repeat(40);
        let body = format!("{content}\n");
        let first_kept = {
            log.append(AgentId::Main, message_entry(user_text("old request")))
                .expect("old user");
            log.append(AgentId::Main, message_entry(assistant_text("old reply")))
                .expect("old assistant");
            let first_kept = log
                .append(AgentId::Main, message_entry(user_text("retained request")))
                .expect("retained user");
            log.append(
                AgentId::Main,
                message_entry(assistant_tool_use("tu-1", "read_file")),
            )
            .expect("retained assistant");
            log.append(
                AgentId::Main,
                message_entry(detailed_text_tool_result(
                    "tu-1",
                    "read_file",
                    &content,
                    "read_file retained.txt",
                    &body,
                )),
            )
            .expect("retained tool result");
            first_kept.id
        };
        log.append_compaction(
            AgentId::Main,
            "SUMMARY".into(),
            first_kept,
            Vec::new(),
            999,
            None,
            None,
            aj_models::types::Usage::default(),
        )
        .expect("compaction");

        let head = log.latest_leaf(AgentId::Main).expect("head");
        let branch = log.all().linearize(&head, AgentId::Main);
        let raw_details = branch
            .entries()
            .iter()
            .find_map(|entry| match &entry.entry {
                LogEntryKind::Message { message }
                    if matches!(message.as_stored_wire(), Some(Message::ToolResult(_))) =>
                {
                    Some(agent_tool_result_details(message))
                }
                _ => None,
            })
            .expect("raw retained tool result");
        assert!(raw_details.get("body").is_none());
        assert_eq!(raw_details["body_ref"]["source"], "content_text");

        let agent_messages = branch.agent_messages();
        let projected_agent = agent_messages
            .iter()
            .find(|message| matches!(message.as_stored_wire(), Some(Message::ToolResult(_))))
            .expect("retained agent tool result");
        let agent_details = agent_tool_result_details(projected_agent);
        assert_eq!(agent_details["summary"], "read_file retained.txt");
        assert_eq!(agent_details["body"], body);
        assert!(agent_details.get("body_ref").is_none());

        let messages = branch.messages(TaskNotification::as_stored);
        let projected_wire = messages
            .iter()
            .find(|message| matches!(message, Message::ToolResult(_)))
            .expect("retained wire tool result");
        let wire_details = wire_tool_result_details(projected_wire);
        assert_eq!(wire_details["body"], body);
        assert!(wire_details.get("body_ref").is_none());
    }

    #[test]
    fn every_append_returns_its_one_based_position() {
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let mut log = SessionLog::create(&persistence).expect("create log");
        assert_eq!(log.last_seq(), 0, "an empty log has nothing appended yet");

        let drafted = vec![
            log.set_system_prompt("p".to_string())
                .expect("system prompt"),
            log.append(
                AgentId::Main,
                LogEntryKind::ModelChange {
                    provider: "prov".into(),
                    model_id: "m".into(),
                    context_window: 0,
                },
            )
            .expect("model change"),
            log.append(
                AgentId::Main,
                LogEntryKind::ThinkingChange {
                    level: "high".into(),
                },
            )
            .expect("thinking change"),
            log.append(
                AgentId::Main,
                LogEntryKind::SpeedChange {
                    speed: "fast".into(),
                },
            )
            .expect("speed change"),
            log.append(
                AgentId::Main,
                LogEntryKind::VerbosityChange {
                    verbosity: "low".into(),
                },
            )
            .expect("verbosity change"),
        ];
        // Entries that do not store the session wait in its draft, and
        // have no position until they are stored.
        assert!(
            !log.path().exists(),
            "settings entries must not materialize a file"
        );
        assert!(drafted.iter().all(|entry| entry.seq == 0));
        assert_eq!((log.last_seq(), log.len()), (0, 5));
        let mut refs = Vec::new();

        let user = log
            .append(AgentId::Main, message_entry(user_text("hi")))
            .expect("user message");
        assert_eq!(log.last_seq(), user.seq);
        refs.push(user.clone());
        let assistant = log
            .append(
                AgentId::Main,
                message_entry(assistant_tool_use("tu-1", "ping")),
            )
            .expect("assistant message");
        refs.push(assistant.clone());
        let spawn = log
            .append_subagent_spawn(
                1,
                assistant.id.clone(),
                "task",
                "agent",
                None,
                false,
                &spawn_settings(),
                false,
            )
            .expect("spawn root");
        refs.push(spawn.clone());
        refs.push(
            log.append_compaction(
                AgentId::Main,
                "sum".to_string(),
                user.id.clone(),
                Vec::new(),
                42,
                None,
                None,
                aj_models::types::Usage::default(),
            )
            .expect("compaction"),
        );
        refs.push(
            log.append(AgentId::Sub(1), message_entry(user_text("subtask")))
                .expect("raw append"),
        );

        // The draft's entries were stored with the first message, in the
        // order they were appended, before it.
        let waited = u64::try_from(drafted.len()).expect("fits u64");
        let total = waited + u64::try_from(refs.len()).expect("fits u64");
        assert_eq!(
            refs.iter().map(|r| r.seq).collect::<Vec<_>>(),
            (waited + 1..=total).collect::<Vec<_>>(),
            "positions are dense and monotone across entry kinds"
        );
        let all = log.all();
        let order: Vec<EntryId> = all
            .entries_in_order()
            .into_iter()
            .map(|entry| entry.id.clone())
            .collect();
        let drafted: Vec<EntryId> = drafted.into_iter().map(|entry| entry.id).collect();
        assert_eq!(order[..drafted.len()], drafted);
        for entry_ref in &refs {
            let index = usize::try_from(entry_ref.seq).expect("fits usize") - 1;
            assert_eq!(order[index], entry_ref.id, "position indexes its own entry");
        }
        assert_eq!(log.last_seq(), total);
    }

    #[test]
    fn snapshots_preserve_their_view_across_writes_and_owner_drop() {
        for resumed in [false, true] {
            let dir = fresh_sessions_dir();
            let persistence = ProjectSessions::new(dir.path().to_path_buf());
            let mut log = SessionLog::create(&persistence).expect("create log");
            log.set_system_prompt("p".to_string())
                .expect("system prompt");
            let user = log
                .append(AgentId::Main, message_entry(user_text("hi")))
                .expect("user message");
            let assistant = log
                .append(AgentId::Main, message_entry(assistant_text("ho")))
                .expect("assistant message");
            log.append_subagent_spawn(
                1,
                assistant.id.clone(),
                "task",
                "agent",
                None,
                false,
                &spawn_settings(),
                false,
            )
            .expect("spawn root");

            if resumed {
                let session_id = log.session_id().to_string();
                drop(log);
                log = SessionLog::resume(&persistence, &session_id).expect("resume fixture");
            }
            let snapshot = log.all();
            let original =
                serde_json::to_vec(&snapshot.entries_in_order()).expect("snapshot contents");
            let ids = |conv: &ThreadHistory| -> Vec<EntryId> {
                conv.entries().iter().map(|e| e.id.clone()).collect()
            };
            assert_eq!(snapshot.session_id(), log.session_id());
            assert_eq!(snapshot.len(), log.len());
            assert_eq!(snapshot.last_seq(), log.last_seq());
            assert_eq!(snapshot.head(), log.head());
            assert_eq!(
                snapshot.latest_leaf(AgentId::Main),
                log.latest_leaf(AgentId::Main)
            );
            assert_eq!(
                snapshot.latest_leaf(AgentId::Sub(1)),
                log.latest_leaf(AgentId::Sub(1))
            );
            assert_eq!(
                ids(&snapshot.linearize(&assistant.id, AgentId::Main)),
                ids(&log.all().linearize(&assistant.id, AgentId::Main))
            );
            for index in 0..=log.len() {
                assert_eq!(
                    snapshot.entries_in_order().get(index).map(|e| &e.id),
                    log.all().entries_in_order().get(index).map(|e| &e.id),
                    "append-order slot {index} differs"
                );
            }

            // The snapshot is a value: appends to the log after it was taken
            // are invisible to it, which is what lets a projection run
            // outside the log lock.
            let later = log
                .append(AgentId::Main, message_entry(user_text("later")))
                .expect("later message");
            assert_eq!(snapshot.last_seq(), 4);
            assert_eq!(log.last_seq(), 5);
            assert!(snapshot.entries_in_order().get(4).is_none());
            assert_eq!(snapshot.head(), Some(&assistant.id));
            assert_eq!(log.head(), Some(&later.id));
            assert!(
                !ids(&log.all().linearize(&later.id, AgentId::Main)).is_empty(),
                "the live log still linearizes its new head"
            );
            assert_eq!(
                ids(&snapshot.linearize(&assistant.id, AgentId::Main)),
                vec![user.id.clone(), assistant.id.clone()],
            );
            let branch = log
                .fork_branch(
                    &user.id,
                    vec![LogEntryKind::Message {
                        message: assistant_text("another branch"),
                    }],
                    None,
                )
                .unwrap();
            let branch = log.bind_branch(branch).unwrap().head().cloned().unwrap();
            assert_eq!(log.head(), Some(&later.id));
            let detached = snapshot.clone();
            drop(snapshot);
            drop(log);
            assert_eq!(detached.head(), Some(&assistant.id));
            assert!(!detached.contains(&later.id));
            assert!(!detached.contains(&branch));
            assert_eq!(
                serde_json::to_vec(&detached.entries_in_order()).expect("detached contents"),
                original,
                "snapshot contents outlive both the writer and the snapshot they were cloned from",
            );
            assert_eq!(
                ids(&detached.linearize(&assistant.id, AgentId::Main)),
                vec![user.id, assistant.id],
            );
        }
    }

    #[test]
    fn appended_ids_are_unique_within_a_log() {
        // The mint-and-retry path must never hand out a duplicate id
        // within one log, even across many appends.
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let mut log = SessionLog::create(&persistence).expect("create log");
        log.set_system_prompt("p".into()).expect("set sp");

        let mut ids = std::collections::HashSet::new();
        {
            for i in 0..200 {
                let id = log
                    .append(AgentId::Main, message_entry(user_text(&format!("m{i}"))))
                    .expect("append message")
                    .id;
                assert!(ids.insert(id), "minted a duplicate id");
            }
        }
    }

    #[test]
    fn head_advances_on_user_append_and_ignores_subagent_append() {
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let mut log = SessionLog::create(&persistence).expect("create log");
        log.set_system_prompt("p".to_string()).expect("set sp");

        // A fresh log has no main-thread head; the system prompt is meta.
        assert!(log.head().is_none());

        let u1 = log
            .append(AgentId::Main, message_entry(user_text("hi")))
            .expect("u1")
            .id;
        assert_eq!(log.head(), Some(&u1), "user append advances the head");

        let a1 = log
            .append(
                AgentId::Main,
                message_entry(assistant_tool_use("tu-1", "agent")),
            )
            .expect("a1")
            .id;
        assert_eq!(log.head(), Some(&a1));

        // A sub-agent spawn and its messages must not touch the head.
        let spawn = log
            .append_subagent_spawn(
                1,
                a1.clone(),
                "task",
                "agent",
                None,
                false,
                &spawn_settings(),
                false,
            )
            .expect("spawn")
            .id;
        assert_eq!(log.head(), Some(&a1), "sub-agent spawn leaves the head");
        assert_eq!(log.latest_leaf(AgentId::Sub(1)), Some(spawn));
        {
            log.append(AgentId::Sub(1), message_entry(user_text("subtask")))
                .expect("sub u");
            log.append(AgentId::Sub(1), message_entry(assistant_text("sub done")))
                .expect("sub a");
        }
        assert_eq!(
            log.head(),
            Some(&a1),
            "sub-agent messages leave the user head"
        );
    }

    #[test]
    fn fork_at_earlier_entry_creates_sibling_branch() {
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());

        let (session_id, u1, tail) = {
            let mut log = SessionLog::create(&persistence).expect("create log");
            log.set_system_prompt("p".to_string()).expect("set sp");
            let (u1, tail) = {
                let u1 = log
                    .append(AgentId::Main, message_entry(user_text("first")))
                    .expect("u1")
                    .id;
                let tail = log
                    .append(AgentId::Main, message_entry(assistant_text("first reply")))
                    .expect("tail")
                    .id;
                (u1, tail)
            };

            let branch = log
                .fork_branch(
                    &u1,
                    vec![LogEntryKind::Message {
                        message: user_text("branch"),
                    }],
                    None,
                )
                .unwrap();
            let branched = log.bind_branch(branch).unwrap().head().cloned().unwrap();
            // The new entry anchors at the earlier head, not the tail.
            let all = log.all();
            let entry = all.get(&branched).expect("branched entry");
            assert_eq!(entry.parent_id.as_ref(), Some(&u1));
            (log.session_id().to_string(), u1, tail)
        };

        // The abandoned tail is still stored after re-resume. The reopened
        // log holds the branch that replaced it.
        let resumed = SessionLog::resume(&persistence, &session_id).expect("resume");
        assert!(
            resumed.find(&tail).expect("look up").is_some(),
            "abandoned tail stays stored"
        );
        assert!(resumed.all().get(&u1).is_some());
    }

    #[test]
    fn fork_validates_entry_thread() {
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());
        let mut log = SessionLog::create(&persistence).expect("create log");
        let sp = log.set_system_prompt("p".to_string()).expect("set sp").id;

        let user_id = log
            .append(AgentId::Main, message_entry(user_text("hi")))
            .expect("u")
            .id;
        let spawn = log
            .append_subagent_spawn(
                1,
                user_id.clone(),
                "task",
                "agent",
                None,
                false,
                &spawn_settings(),
                false,
            )
            .expect("spawn")
            .id;
        let sub_msg = log
            .append(AgentId::Sub(1), message_entry(user_text("subtask")))
            .expect("sub u")
            .id;

        for at in [&user_id, &sp] {
            log.fork_branch(
                at,
                vec![LogEntryKind::Message {
                    message: user_text("fork"),
                }],
                None,
            )
            .unwrap();
        }
        let before = fingerprint(&log);
        for at in [sub_msg, spawn, "does-not-exist".to_string()] {
            assert!(matches!(
                log.fork_branch(
                    &at,
                    vec![LogEntryKind::Message {
                        message: user_text("invalid")
                    }],
                    None
                ),
                Err(SessionError::InvalidHead(_))
            ));
            assert_eq!(fingerprint(&log), before);
        }
        assert_eq!(log.head(), Some(&user_id));
    }

    #[test]
    fn historical_read_shortens_linearize_without_changing_main() {
        let dir = fresh_sessions_dir();
        let persistence = ProjectSessions::new(dir.path().to_path_buf());

        let (session_id, u1, u2) = {
            let mut log = SessionLog::create(&persistence).expect("create log");
            log.set_system_prompt("p".to_string()).expect("set sp");
            let (u1, u2) = {
                let u1 = log
                    .append(AgentId::Main, message_entry(user_text("one")))
                    .expect("u1")
                    .id;
                let u2 = log
                    .append(AgentId::Main, message_entry(user_text("two")))
                    .expect("u2")
                    .id;
                (u1, u2)
            };
            (log.session_id().to_string(), u1, u2)
        };

        let resumed = SessionLog::resume(&persistence, &session_id).expect("resume");
        // Resume initializes the head to the latest user leaf.
        assert_eq!(resumed.head(), Some(&u2));
        let head = resumed.head().cloned().expect("head");
        assert_eq!(
            resumed
                .all()
                .linearize(&head, AgentId::Main)
                .message_count(),
            2
        );

        // Moving the head back to the first message yields the shorter path.
        let snapshot = resumed
            .branch_read_at(&u1)
            .unwrap()
            .unwrap()
            .read()
            .unwrap();
        let convo = snapshot.linearize(&u1, AgentId::Main);
        assert_eq!(resumed.head(), Some(&u2));
        assert_eq!(convo.message_count(), 1);
        match &convo.entries()[0].entry {
            LogEntryKind::Message { message } => {
                assert!(matches!(message.as_stored_wire(), Some(Message::User(_))));
            }
            other => panic!("expected the first user message, got {other:?}"),
        }
    }
}
