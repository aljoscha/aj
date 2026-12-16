//! Task records: the durable form of the background tasks, the commands
//! that outlive the process.
//!
//! A task is recorded before its command runs, so none is running without
//! a row a later process can find it by.
//!
//! A task's row is removed when the command is seen to end, in the
//! transaction that saves its task notification. A crash before that
//! transaction leaves the row, and the next process to select its branch
//! looks at the command again. A crash after it leaves the notification,
//! which is delivered once as other pending work is (see
//! [`crate::pending`]). From that commit on the notification waits for its
//! owner's agent in this host too.
//!
//! A command its tool call waits for ends with the process and has no row.
//!
//! A row belongs to the thread of the agent that started the
//! command, by the rule pending work follows. A command runs in a turn,
//! and a turn runs on a thread, so its agent always has one.
//!
//! A write the database was too busy to take changed nothing and reports
//! [`SessionError::is_busy`].

use std::path::PathBuf;

use aj_agent::events::AgentId;
use aj_agent::message::AgentMessage;
use chrono::{DateTime, Utc};

use crate::SessionError;
use crate::sqlite::{SqliteError, TaskRow, ThreadId};

/// A task record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskRecord {
    /// The task id users see, unique within one Main thread and its sub-agents.
    pub id: usize,
    /// The agent that started the command and receives its notification.
    pub owner: AgentId,
    /// The tool call that launched the command.
    pub call_id: String,
    pub command: String,
    /// The process that runs the command.
    pub pid: u32,
    /// When that process started, on the system's own clock. It tells the
    /// process from a later one with the same pid.
    pub process_start: u64,
    pub output_path: PathBuf,
    pub exit_path: PathBuf,
    pub started_at: DateTime<Utc>,
}

impl crate::log::StoreHandle {
    /// Highest task ID minted on the selected Main thread.
    pub(crate) fn last_task_id(&self) -> Result<usize, SessionError> {
        let main = self.held().main;
        self.last_task_id_for(main)
    }

    pub(crate) fn last_task_id_for(&self, main: Option<ThreadId>) -> Result<usize, SessionError> {
        let last = match (&self.store, main) {
            (Some(store), Some(main)) => store.last_task(&self.session_id, main)?,
            _ => 0,
        };
        Ok(usize::try_from(last).unwrap_or(usize::MAX))
    }

    /// Allocate a committed task id. A draft cannot start a task.
    pub(crate) fn allocate_task(&self, main: ThreadId) -> Result<usize, SessionError> {
        let id = self.writable()?.allocate_task(&self.session_id, main)?;
        usize::try_from(id)
            .map_err(|_| crate::sqlite::SqliteError::Invalid("task id exceeds usize".into()).into())
    }

    pub(crate) fn start_task_for(
        &self,
        owner: (AgentId, ThreadId),
        task: &TaskRecord,
    ) -> Result<(), SessionError> {
        let row = TaskRow {
            id: wide(task.id),
            call_id: task.call_id.clone(),
            command: task.command.clone(),
            pid: task.pid,
            process_start: task.process_start,
            output_path: path_text(&task.output_path)?,
            exit_path: path_text(&task.exit_path)?,
            started_at: task.started_at,
        };
        let session = &self.session_id;
        Ok(self.writable()?.insert_task(session, owner, &row)?)
    }

    /// End task `id` of `owner`: remove its record, if it has one, and save
    /// its notification in one transaction, then hold the notification as
    /// waiting for the owner's agent. On an error nothing happened.
    pub(crate) fn finish_task(
        &self,
        id: usize,
        owner: AgentId,
        notification: &AgentMessage,
    ) -> Result<(), SessionError> {
        let thread = self.held().thread(owner);
        self.finish_task_for(id, thread.map(|thread| (owner, thread)), notification)
    }

    pub(crate) fn finish_task_for(
        &self,
        id: usize,
        owner: Option<(AgentId, ThreadId)>,
        notification: &AgentMessage,
    ) -> Result<(), SessionError> {
        let store = self.writable()?;
        let owner =
            owner.ok_or_else(|| crate::sqlite::SqliteError::NoThread(format!("task {id}")))?;
        let item = aj_agent::queue::Waiting::TaskNotification(notification.clone());
        let row = crate::pending::row(&item)?;
        let saved = store.finish_task(&self.session_id, owner, wide(id), &row)?;
        if let Some(thread) = saved {
            self.held().hold(thread, item);
        }
        Ok(())
    }

    /// The running tasks recorded for `owner`, whose thread the store
    /// holds as `thread_id`, in id order.
    pub(crate) fn tasks_of(
        &self,
        owner: AgentId,
        thread_id: ThreadId,
    ) -> Result<Vec<TaskRecord>, SessionError> {
        let rows = match &self.store {
            Some(store) => store.tasks(&self.session_id, thread_id)?,
            None => Vec::new(),
        };
        Ok(rows
            .into_iter()
            .map(|row| TaskRecord {
                id: usize::try_from(row.id).unwrap_or(usize::MAX),
                owner,
                call_id: row.call_id,
                command: row.command,
                pid: row.pid,
                process_start: row.process_start,
                output_path: row.output_path.into(),
                exit_path: row.exit_path.into(),
                started_at: row.started_at,
            })
            .collect())
    }
}

fn wide(id: usize) -> u64 {
    u64::try_from(id).unwrap_or(u64::MAX)
}

fn path_text(path: &std::path::Path) -> Result<String, SqliteError> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| SqliteError::Invalid(format!("{path:?} is not valid UTF-8")))
}
