//! Branch directory metadata, independent of loaded transcripts and runtimes.

use chrono::{DateTime, Utc};

/// The stored Main thread that owns a branch.
pub type BranchId = i64;

/// One durable Main thread, including a branch saved before its first message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BranchSummary {
    pub id: BranchId,
    /// The thread and position this branch continues from. The parent
    /// may survive only as shared history, absent from the directory.
    pub parent: Option<(BranchId, u64)>,
    /// The tip entry, or the fork point before this branch has an entry.
    /// A root without an entry has no head.
    pub head: Option<String>,
    pub tag: Option<String>,
    pub archived: bool,
    /// This Main thread or an owned child has a stored working turn.
    /// It is interrupted only when no live host runtime owns that turn.
    /// This read neither opens runtimes nor changes recovery state.
    pub has_open_turn: bool,
    /// Latest position on this Main thread or a child it owns, zero for an empty root.
    pub last_seq: u64,
    /// Latest owned activity timestamp, falling back to the session's first entry.
    /// An empty root uses its session creation time. Legacy history with no
    /// timestamp uses the Unix epoch. Naming and archiving change none of these.
    pub last_activity: DateTime<Utc>,
}

impl crate::ProjectSessions {
    /// Stored user thread IDs in creation order, including archived and empty
    /// threads. One snapshot distinguishes an absent session (`None`, including
    /// drafts and legacy files) from a stored session missing its user thread
    /// (`Some` with an empty list). Does not read activity or import history.
    pub fn user_threads(
        &self,
        session: &str,
    ) -> Result<Option<Vec<BranchId>>, crate::SessionError> {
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
    pub fn branch_directory(&self) -> Result<Vec<(String, BranchSummary)>, crate::SessionError> {
        match self.sqlite_reader()? {
            Some(store) => Ok(store.branch_directory(None)?),
            None => Ok(Vec::new()),
        }
    }

    /// List stored branches in creation order without importing a legacy file or opening an
    /// agent. An absent session has no branches. Existing database migrations
    /// follow the same upgrade policy as other store reads.
    pub fn branches(&self, session: &str) -> Result<Vec<BranchSummary>, crate::SessionError> {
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
        branch: BranchId,
    ) -> Result<Option<String>, crate::SessionError> {
        Ok(self.branch_annotations(session, branch)?.tag)
    }

    /// Read a branch's archive marker with the same membership checks as its tag.
    pub fn read_branch_archived(
        &self,
        session: &str,
        branch: BranchId,
    ) -> Result<bool, crate::SessionError> {
        Ok(self.branch_annotations(session, branch)?.archived)
    }

    fn branch_annotations(
        &self,
        session: &str,
        branch: BranchId,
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
        branch: BranchId,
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
        branch: BranchId,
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
