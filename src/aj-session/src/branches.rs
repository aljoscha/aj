//! Thread directory metadata, independent of loaded transcripts and runtimes.

use chrono::{DateTime, Utc};

/// The stored identity of a thread.
pub use aj_session_format::ThreadId;

/// One durable user thread, including a fork saved before its first message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadSummary {
    pub id: ThreadId,
    /// The thread and position this branch continues from. The parent
    /// may survive only as shared history, absent from the directory.
    pub parent: Option<(ThreadId, u64)>,
    /// The tip entry, or the fork point before this branch has an entry.
    /// A root without an entry has no head.
    pub head: Option<String>,
    pub tag: Option<String>,
    pub archived: bool,
    /// This user thread or an owned child has a stored working turn.
    /// It is interrupted only when no live host runtime owns that turn.
    /// This read neither opens runtimes nor changes recovery state.
    pub has_open_turn: bool,
    /// Latest position on this user thread or a child it owns, zero for an empty root.
    pub last_seq: u64,
    /// Latest owned activity timestamp, falling back to the session's first entry.
    /// An empty root uses its session creation time. Legacy history with no
    /// timestamp uses the Unix epoch. Naming and archiving change none of these.
    pub last_activity: DateTime<Utc>,
}

pub struct WriterInfo {
    pub tag: Option<String>,
    pub archived: bool,
    pub clock: u64,
    pub updated_at: DateTime<Utc>,
    pub last_activity: DateTime<Utc>,
}

impl crate::ProjectSessions {
    /// Store-wide lookup. Retained ancestors and sub-agents cannot be opened
    /// as independent conversations.
    pub fn user_thread_session(
        &self,
        thread: ThreadId,
    ) -> Result<Option<String>, crate::SessionError> {
        let Some(store) = self.sqlite_reader()? else {
            return Ok(None);
        };
        Ok(store
            .user_thread_session(thread)?
            .map(|session| session.to_string()))
    }

    pub fn writer_info(
        &self,
        session: &str,
        id: ThreadId,
    ) -> Result<WriterInfo, crate::SessionError> {
        Ok(self
            .sqlite_reader()?
            .ok_or_else(|| crate::SessionError::NotStored(session.into()))?
            .writer_info(session, id)?)
    }

    pub fn first_user_thread(
        &self,
        session: &str,
    ) -> Result<Option<ThreadId>, crate::SessionError> {
        match self.sqlite_reader()? {
            Some(store) => Ok(store.first_user_thread(session)?),
            None => Ok(None),
        }
    }

    pub fn has_user_thread(
        &self,
        session: &str,
        thread: ThreadId,
    ) -> Result<bool, crate::SessionError> {
        match self.sqlite_reader()? {
            Some(store) => Ok(store.has_user_thread(session, thread)?),
            None => Ok(false),
        }
    }

    /// The first two user threads suffice to detect an ambiguous shortcut.
    pub fn user_thread_candidates(
        &self,
        session: &str,
    ) -> Result<Option<Vec<ThreadId>>, crate::SessionError> {
        match self.sqlite_reader()? {
            Some(store) => Ok(store.user_threads_up_to(session, 2)?),
            None => Ok(None),
        }
    }

    /// Stored user thread IDs in creation order, including archived and empty
    /// threads. One snapshot distinguishes an absent session (`None`, including
    /// drafts and legacy files) from a stored session missing its user thread
    /// (`Some` with an empty list). Does not read activity or import history.
    pub fn user_threads(
        &self,
        session: &str,
    ) -> Result<Option<Vec<ThreadId>>, crate::SessionError> {
        if !crate::is_valid_session_id(session) {
            return Err(crate::sqlite::SqliteError::InvalidSessionId(session.into()).into());
        }
        match self.sqlite_reader()? {
            Some(store) => Ok(store.user_threads(session)?),
            None => Ok(None),
        }
    }

    /// All durable user threads in this project, in creation order per session.
    /// One store query, with no runtime opens or legacy imports.
    pub fn branch_directory(&self) -> Result<Vec<(String, ThreadSummary)>, crate::SessionError> {
        match self.sqlite_reader()? {
            Some(store) => Ok(store.branch_directory(None)?),
            None => Ok(Vec::new()),
        }
    }

    /// List stored branches in creation order without importing a legacy file or opening an
    /// agent. An absent session has no branches. Existing database migrations
    /// follow the same upgrade policy as other store reads.
    pub fn branches(&self, session: &str) -> Result<Vec<ThreadSummary>, crate::SessionError> {
        if !crate::is_valid_session_id(session) {
            return Err(crate::sqlite::SqliteError::InvalidSessionId(session.into()).into());
        }
        match self.sqlite_reader()? {
            Some(store) => Ok(store.branches(session)?),
            None => Ok(Vec::new()),
        }
    }

    /// Read a branch's tag without loading its transcript. A missing session
    /// or a thread that is not its Main thread is refused.
    pub fn read_branch_tag(
        &self,
        session: &str,
        branch: ThreadId,
    ) -> Result<Option<String>, crate::SessionError> {
        Ok(self.branch_annotations(session, branch)?.tag)
    }

    /// Read a branch's archive marker with the same membership checks as its tag.
    pub fn read_branch_archived(
        &self,
        session: &str,
        branch: ThreadId,
    ) -> Result<bool, crate::SessionError> {
        Ok(self.branch_annotations(session, branch)?.archived)
    }

    fn branch_annotations(
        &self,
        session: &str,
        branch: ThreadId,
    ) -> Result<crate::sqlite::SessionAnnotations, crate::SessionError> {
        let store = self
            .sqlite_reader()?
            .ok_or_else(|| crate::SessionError::NotStored(session.into()))?;
        Ok(store.branch_annotations(session, branch)?)
    }

    /// Set a normalized branch tag. The caller holds the session's writer
    /// lock. A missing session or a thread that is not its Main thread is
    /// refused. The first surviving Main thread's tag is also the session display tag.
    /// This does not change activity time.
    pub fn write_branch_tag(
        &self,
        session: &str,
        branch: ThreadId,
        tag: Option<&str>,
    ) -> Result<(), crate::SessionError> {
        if !self.in_database(session)? {
            return Err(crate::SessionError::NotStored(session.into()));
        }
        Ok(self.sqlite_writer()?.set_branch_tag(session, branch, tag)?)
    }

    /// Set a branch's archive marker under the session's writer lock.
    /// Archiving changes no execution state or session metadata.
    pub fn write_branch_archived(
        &self,
        session: &str,
        branch: ThreadId,
        archived: bool,
    ) -> Result<(), crate::SessionError> {
        if !self.in_database(session)? {
            return Err(crate::SessionError::NotStored(session.into()));
        }
        Ok(self
            .sqlite_writer()?
            .set_branch_archived(session, branch, archived)?)
    }
}
