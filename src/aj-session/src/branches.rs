//! Thread directory metadata, independent of loaded transcripts and runtimes.

use chrono::{DateTime, Utc};

/// The stored identity of a thread.
pub use aj_session_format::ThreadId;

/// One durable user thread, including a fork saved before its first message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadSummary {
    pub id: ThreadId,
    /// The thread and position this thread continues from. The parent
    /// may survive only as shared history, absent from the directory.
    pub parent: Option<(ThreadId, u64)>,
    /// The tip entry, or the fork point before this thread has an entry.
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
    pub fn thread_directory_rows(
        &self,
    ) -> Result<Vec<(String, ThreadSummary)>, crate::SessionError> {
        match self.sqlite_reader()? {
            Some(store) => Ok(store.thread_directory_rows(None)?),
            None => Ok(Vec::new()),
        }
    }

    /// List stored threads in creation order without importing a legacy file or opening an
    /// agent. An absent session has no threads. Existing database migrations
    /// follow the same upgrade policy as other store reads.
    pub fn thread_summaries(
        &self,
        session: &str,
    ) -> Result<Vec<ThreadSummary>, crate::SessionError> {
        if !crate::is_valid_session_id(session) {
            return Err(crate::sqlite::SqliteError::InvalidSessionId(session.into()).into());
        }
        match self.sqlite_reader()? {
            Some(store) => Ok(store.thread_summaries(session)?),
            None => Ok(Vec::new()),
        }
    }

    /// Read a thread's tag without loading its transcript. A missing session
    /// or a thread that is not its user thread is refused.
    pub fn read_thread_tag(
        &self,
        session: &str,
        thread: ThreadId,
    ) -> Result<Option<String>, crate::SessionError> {
        Ok(self.thread_annotations(session, thread)?.tag)
    }

    /// Read a thread's archive marker with the same membership checks as its tag.
    pub fn read_thread_archived(
        &self,
        session: &str,
        thread: ThreadId,
    ) -> Result<bool, crate::SessionError> {
        Ok(self.thread_annotations(session, thread)?.archived)
    }

    fn thread_annotations(
        &self,
        session: &str,
        thread: ThreadId,
    ) -> Result<crate::sqlite::SessionAnnotations, crate::SessionError> {
        let store = self
            .sqlite_reader()?
            .ok_or_else(|| crate::SessionError::NotStored(session.into()))?;
        Ok(store.thread_annotations(session, thread)?)
    }

    /// Set a normalized thread tag. The caller holds the session's writer
    /// lock. A missing session or a thread that is not its user thread is
    /// refused. The first surviving user thread's tag is also the session display tag.
    /// This does not change activity time.
    pub fn write_thread_tag(
        &self,
        session: &str,
        thread: ThreadId,
        tag: Option<&str>,
    ) -> Result<(), crate::SessionError> {
        if !self.in_database(session)? {
            return Err(crate::SessionError::NotStored(session.into()));
        }
        Ok(self.sqlite_writer()?.set_thread_tag(session, thread, tag)?)
    }

    /// Set a thread's archive marker under the session's writer lock.
    /// Archiving changes no execution state or session metadata.
    pub fn write_thread_archived(
        &self,
        session: &str,
        thread: ThreadId,
        archived: bool,
    ) -> Result<(), crate::SessionError> {
        if !self.in_database(session)? {
            return Err(crate::SessionError::NotStored(session.into()));
        }
        Ok(self
            .sqlite_writer()?
            .set_thread_archived(session, thread, archived)?)
    }
}
