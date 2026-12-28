//! Branch-bound handles to a session's shared writer: its entries, pending
//! inputs, task records, turn state and labels. Runtime ownership never
//! follows a client's selection.
//!
//! A write of the log goes through [`JournalGuard::record`], under the log
//! lock: it appends, then sends the entries it committed to the journal's
//! [`Journal::stream`], still under that lock. The stream's order is
//! therefore the order of commits. Each branch subscriber is given the
//! entries its branch displays, with their epoch-local cursors and threads.
//!
//! Two kinds of write do not take the log lock, because their callers
//! cannot wait for whoever holds it. A task record
//! ([`Journal::start_task`] and its siblings) is written where a command
//! was just spawned and nothing may await before its record exists. A
//! turn's end ([`Journal::set_turn`]) and a task's end
//! ([`Journal::finish_task`]) are written by an agent's turn and by
//! drivers that must finish while a client's request holds the log. They
//! append no entry, so they publish nothing, and they write on the same
//! connection as the log does, one write at a time.
//!
//! A branch hands its [`Journal`] to its agents as their
//! [`SessionStore`]. An agent calls it for each thing it wants stored, and
//! holds the thing only once the call has returned. So a message is in the
//! store before the agent holds it and before any client is given it, and
//! a refused write stops the turn.
//!
//! Every other write (a compaction checkpoint, a settings change, a goal
//! entry) calls [`Journal::record`] itself.
//!
//! The journal is also where the session's agents and its host find what
//! waits for an agent (see [`crate::pending`]). An agent takes a waiting
//! item through [`SessionStore::take_waiting`], which stores the message
//! it becomes and removes its row in one transaction. A host changes an
//! agent's pending input through [`Journal::edit_input`]. Both hold the
//! log lock, so neither comes between the other's read and its commit.
//!
//! The stream also carries what is only announced: what an agent emits on
//! its bus reaches it through [`Journal::forward`], and what the host
//! announces through [`Journal::announce`], each in the order it was
//! announced. Nothing is stored for an announcement and nothing is rebuilt
//! from one.
//!
//! The entries of a draft are not stored, so nothing is published for them
//! until the draft is created: by the first input
//! ([`Journal::edit_input`]) or the first write of work. A name alone
//! remains in the initial draft. The first durable write
//! publishes them with its own.
//!
//! # A busy database
//!
//! A write that finds the database locked by another connection waits for
//! it inside SQLite, on the thread that makes the write, for as long as
//! the store's busy timeout says. A write still refused then has changed
//! nothing and fails with the busy error ([`SessionError::is_busy`]). That
//! refuses the one action it was for, a turn for example, and the log
//! stays writable.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex as StdMutex};

use aj_agent::bus::{EventSubscriptions, SubscriptionHandle, listener_from_sync};
use aj_agent::events::{AgentEvent, AgentId, CompactionReason, SubAgentConclusion};
use aj_agent::message::AgentMessage;
use aj_agent::queue::{QueueEdit, WaitingKind, WaitingList};
use aj_agent::store::{RunEnd, SessionStore, StoreFuture, SubAgentStart, TurnEnd};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::sync::{Mutex as TokioMutex, MutexGuard as TokioMutexGuard};

use crate::ThreadId;
use crate::log::{Entries, EntryRef, LogEntryKind, SessionError, SessionLog};
use crate::tasks::TaskRecord;
use crate::turn::TurnState;

/// One item of a journal's stream.
#[derive(Debug, Clone)]
pub enum Committed {
    /// What one write committed: every entry with its position and
    /// thread, in commit order, and the session update timestamp stored by
    /// the last commit in this batch.
    Entries(Entries, chrono::DateTime<chrono::Utc>),
    /// Something announced and not stored. It names no entry: what an
    /// entry shows, a client shows from the entry.
    Event { event: AgentEvent },
    /// An announcement from a permanently bound branch runtime.
    ThreadEvent { branch: ThreadId, event: AgentEvent },
}

/// A permanently bound runtime store over the session's one writer.
/// Clones share both ownership identity and the session's commit stream.
#[derive(Clone)]
pub struct Journal {
    inner: Arc<JournalInner>,
    binding: Arc<Binding>,
}

struct Binding {
    /// Empty only until an initial draft's first durable action creates its
    /// thread. It is set once, never changed by navigation or a sibling write.
    id: Arc<std::sync::OnceLock<ThreadId>>,
    forwarding: StdMutex<Option<SubscriptionHandle>>,
}

struct JournalInner {
    timeline: crate::sqlite::Timeline,
    log: Arc<TokioMutex<SessionLog>>,
    stream: StdMutex<Vec<Subscription>>,
    writer: crate::log::SharedStore,
    held: crate::log::SharedHeld,
}

struct Subscription {
    branch: Arc<std::sync::OnceLock<ThreadId>>,
    sink: UnboundedSender<Committed>,
}

pub struct JournalGuard<'a> {
    journal: &'a Journal,
    log: TokioMutexGuard<'a, SessionLog>,
}

impl Journal {
    pub fn new(log: Arc<TokioMutex<SessionLog>>) -> Self {
        let (writer, held, binding, timeline) = {
            let mut log = log.try_lock().expect("a new journal's log is not held");
            log.take_committed();
            let id = log.current_branch_id();
            if let Some(id) = id {
                log.bind_branch(id)
                    .expect("the current branch is already open");
            }
            (
                log.share_writer(),
                log.share_held(),
                log.runtime_binding(),
                log.timeline.clone(),
            )
        };
        Self {
            inner: Arc::new(JournalInner {
                timeline,
                log,
                stream: StdMutex::new(Vec::new()),
                writer,
                held,
            }),
            binding: Arc::new(Binding {
                id: binding,
                forwarding: StdMutex::new(None),
            }),
        }
    }

    /// The Main-local activity number at a publication cursor. Directory
    /// activity must remain comparable after a new epoch reorders forks.
    pub fn activity_at(&self, cursor: u64) -> u64 {
        self.id()
            .map_or(0, |id| self.inner.timeline.local(id, cursor))
    }

    /// The owning Main thread, absent only before an initial draft is saved.
    pub fn id(&self) -> Option<ThreadId> {
        self.binding.id.get().copied()
    }

    pub async fn branch(&self, id: ThreadId) -> Result<Self, SessionError> {
        self.inner.log.lock().await.bind_branch(id)?;
        Ok(Self {
            inner: Arc::clone(&self.inner),
            binding: Arc::new(Binding {
                id: Arc::new(std::sync::OnceLock::from(id)),
                forwarding: StdMutex::new(None),
            }),
        })
    }

    /// Fork and its first durable action commit together. A fork at a tip is
    /// still a new owner, not an alias for the source runtime.
    pub async fn fork_branch(
        &self,
        at: &crate::EntryId,
        entries: Vec<LogEntryKind>,
        input: Option<aj_agent::queue::Waiting>,
    ) -> Result<Self, SessionError> {
        let mut log = self.inner.log.lock().await;
        let result = log.fork_branch(at, entries, input);
        self.publish(&mut log);
        let id = result?;
        // Creation installed the new thread and ownership caches in the same
        // critical section. Returning its binding cannot fail after acceptance.
        Ok(Self {
            inner: Arc::clone(&self.inner),
            binding: Arc::new(Binding {
                id: Arc::new(std::sync::OnceLock::from(id)),
                forwarding: StdMutex::new(None),
            }),
        })
    }

    pub fn store(&self) -> Arc<dyn SessionStore> {
        Arc::new(self.clone())
    }

    /// Keep this branch's bus subscribed for this binding's lifetime.
    pub fn forward(&self, bus: &EventSubscriptions) {
        // The listener must not retain its own subscription through Binding.
        let inner = Arc::downgrade(&self.inner);
        let binding = Arc::downgrade(&self.binding);
        let listener = bus.subscribe(listener_from_sync(move |event| {
            if let (Some(inner), Some(binding)) = (inner.upgrade(), binding.upgrade()) {
                Journal { inner, binding }.announce(event.clone());
            }
        }));
        *self
            .binding
            .forwarding
            .lock()
            .expect("journal subscription mutex poisoned") = Some(listener);
    }

    pub fn announce(&self, event: AgentEvent) {
        self.send(match self.id() {
            Some(branch) => Committed::ThreadEvent { branch, event },
            None => Committed::Event { event },
        });
    }

    /// Subscribe to this branch's commits and announcements in publication
    /// order. Commits contain only entries visible on this branch, retaining
    /// their epoch-local cursor positions. Sibling announcements are not delivered.
    /// Opening another branch never steals an existing receiver.
    pub fn subscribe(&self) -> UnboundedReceiver<Committed> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        self.inner
            .stream
            .lock()
            .expect("journal stream mutex poisoned")
            .push(Subscription {
                branch: Arc::clone(&self.binding.id),
                sink: tx,
            });
        rx
    }

    pub fn stream(&self) -> UnboundedReceiver<Committed> {
        self.subscribe()
    }

    /// Close the whole session for writing before releasing its host lock.
    /// Ending or hiding one branch must not call this. This takes the writer
    /// lock, not the log lock, and neither stores a turn end nor closes readers
    /// or announcement streams. Later writes through any sibling are refused.
    pub fn close(&self) {
        self.writer().close();
    }
    /// The first failed write, retained even after shutdown seals the writer.
    pub fn write_failure(&self) -> Option<crate::PersistenceFailure> {
        self.writer().write_failure()
    }
    pub fn is_closed(&self) -> bool {
        self.writer().is_closed()
    }
    fn writer(&self) -> std::sync::MutexGuard<'_, crate::log::StoreHandle> {
        self.inner.writer.lock().expect("SQLite mutex poisoned")
    }
    fn held(&self) -> std::sync::MutexGuard<'_, crate::log::Held> {
        self.inner.held.lock().expect("held state mutex poisoned")
    }

    /// Whether this branch owns the child's execution, not merely its history.
    pub fn owns_sub_agent(&self, n: usize) -> bool {
        self.id()
            .is_some_and(|id| self.held().bound_owner(id, AgentId::Sub(n)).is_ok())
    }
    /// This runtime's turn state for an owned agent. An initial draft or
    /// an unowned child reports idle, even if its history is visible.
    pub fn turn(&self, agent: AgentId) -> TurnState {
        self.id()
            .map(|id| self.held().bound_turn(id, agent))
            .unwrap_or_default()
    }
    pub fn waiting(&self, agent: AgentId) -> WaitingList {
        self.id()
            .map(|id| self.held().bound_waiting(id, agent))
            .unwrap_or_default()
    }
    pub fn all_waiting(&self) -> Vec<(AgentId, WaitingList)> {
        let Some(id) = self.id() else {
            return Vec::new();
        };
        let held = self.held();
        held.bound_agents(id)
            .into_iter()
            .map(|agent| (agent, held.bound_waiting(id, agent)))
            .filter(|(_, waiting)| !waiting.is_empty())
            .collect()
    }
    pub fn working_subs(&self) -> Vec<usize> {
        let Some(id) = self.id() else {
            return Vec::new();
        };
        let held = self.held();
        held.bound_agents(id)
            .into_iter()
            .filter_map(|agent| match agent {
                AgentId::Sub(n) if held.bound_turn(id, agent) == TurnState::Working => Some(n),
                _ => None,
            })
            .collect()
    }
    pub fn interrupted(&self) -> Vec<AgentId> {
        let Some(id) = self.id() else {
            return Vec::new();
        };
        let held = self.held();
        held.bound_agents(id)
            .into_iter()
            .filter(|&agent| held.bound_turn(id, agent) == TurnState::Interrupted)
            .collect()
    }
    fn owner(&self, agent: AgentId) -> Result<(AgentId, ThreadId), SessionError> {
        let id = self.id().ok_or_else(|| {
            crate::sqlite::SqliteError::NoThread("an unsaved initial draft".into())
        })?;
        Ok(self.held().bound_owner(id, agent)?)
    }
    /// Store the owned agent's turn state without taking the log lock.
    /// An unsaved draft or an unowned child is refused.
    pub fn set_turn(&self, agent: AgentId, turn: TurnState) -> Result<(), SessionError> {
        self.writer().set_turn_for(self.owner(agent)?.1, turn)
    }
    pub fn allocate_task(&self) -> Result<usize, SessionError> {
        self.writer().allocate_task(self.owner(AgentId::Main)?.1)
    }
    pub fn start_task(&self, task: &TaskRecord) -> Result<(), SessionError> {
        self.writer().start_task_for(self.owner(task.owner)?, task)
    }
    /// Replace the task record with its pending notification atomically.
    /// The task number is meaningful only on this Main thread. Resolve
    /// `owner` here even when a sibling is currently selected.
    pub fn finish_task(
        &self,
        id: usize,
        owner: AgentId,
        notification: &AgentMessage,
    ) -> Result<(), SessionError> {
        self.writer()
            .finish_task_for(id, Some(self.owner(owner)?), notification)
    }
    pub async fn lock(&self) -> JournalGuard<'_> {
        JournalGuard {
            journal: self,
            log: self.inner.log.lock().await,
        }
    }
    pub async fn record<T>(
        &self,
        write: impl FnOnce(&mut crate::log::ThreadLog<'_>) -> Result<T, SessionError>,
    ) -> Result<T, SessionError> {
        self.lock().await.record(write)
    }
    pub async fn record_with<T, E: From<SessionError>>(
        &self,
        write: impl FnOnce(&mut crate::log::ThreadLog<'_>) -> Result<T, E>,
    ) -> Result<T, E> {
        self.lock().await.record_with(write)
    }
    pub async fn edit_input(
        &self,
        agent: AgentId,
        edit: QueueEdit<'_>,
    ) -> Result<Option<String>, SessionError> {
        self.record(|log| log.edit_input(agent, edit)).await
    }
    pub async fn compaction_failed(
        &self,
        agent: AgentId,
        reason: CompactionReason,
        tokens_before: u64,
        error: &str,
    ) -> Result<EntryRef, SessionError> {
        self.record(|log| {
            log.append(
                agent,
                LogEntryKind::CompactionFailed {
                    reason,
                    tokens_before,
                    error: error.to_owned(),
                },
            )
        })
        .await
    }
    fn publish(&self, log: &mut SessionLog) {
        if let Some((committed, at)) = log.take_committed() {
            let mut subscriptions = self
                .inner
                .stream
                .lock()
                .expect("journal stream mutex poisoned");
            subscriptions.retain(|subscription| {
                if subscription.sink.is_closed() {
                    return false;
                }
                let view = crate::log::ThreadAccess {
                    log: &*log,
                    id: subscription.branch.get().copied(),
                };
                let visible = view.visible_entries(&committed);
                visible.entries.is_empty()
                    || subscription
                        .sink
                        .send(Committed::Entries(visible, at))
                        .is_ok()
            });
        }
    }
    fn send(&self, item: Committed) {
        let mut subscriptions = self
            .inner
            .stream
            .lock()
            .expect("journal stream mutex poisoned");
        subscriptions.retain(|subscription| {
            if subscription.sink.is_closed() {
                return false;
            }
            let matches = match &item {
                Committed::ThreadEvent { branch, .. } => subscription.branch.get() == Some(branch),
                Committed::Event { .. } => Arc::ptr_eq(&subscription.branch, &self.binding.id),
                Committed::Entries(..) => unreachable!("commits are filtered under the log lock"),
            };
            !matches || subscription.sink.send(item.clone()).is_ok()
        });
    }
}

impl JournalGuard<'_> {
    /// Read this branch without permitting an unpublished write.
    pub fn branch(&self) -> crate::log::ThreadReadLog<'_> {
        self.view()
    }
    fn view(&self) -> crate::log::ThreadReadLog<'_> {
        crate::log::ThreadAccess {
            log: &*self.log,
            id: self.journal.id(),
        }
    }
    pub fn record<T>(
        &mut self,
        write: impl FnOnce(&mut crate::log::ThreadLog<'_>) -> Result<T, SessionError>,
    ) -> Result<T, SessionError> {
        self.record_with(write)
    }

    /// Record a composed operation whose caller propagates a wider error.
    /// Its committed entries are published even if a later step fails.
    pub fn record_with<T, E: From<SessionError>>(
        &mut self,
        write: impl FnOnce(&mut crate::log::ThreadLog<'_>) -> Result<T, E>,
    ) -> Result<T, E> {
        self.journal.writer().ensure_writable()?;
        if self.journal.id().is_none() && !self.log.owns_draft_binding(&self.journal.binding.id) {
            return Err(
                SessionError::InvalidAppend("the initial draft was abandoned".into()).into(),
            );
        }
        let result = write(&mut crate::log::ThreadAccess {
            log: &mut *self.log,
            id: self.journal.id(),
        });
        self.journal.publish(&mut self.log);
        result
    }
    pub fn visible_entries(&self, entries: &Entries) -> Entries {
        self.view().visible_entries(entries)
    }
    pub fn id(&self) -> Option<ThreadId> {
        self.journal.id()
    }
    pub fn head(&self) -> Option<&crate::EntryId> {
        self.log.bound_head(self.journal.id())
    }
    pub fn branch_read(&self, agent: AgentId) -> crate::ThreadRead {
        self.view().branch_read(agent)
    }
    pub fn client_read(&self) -> crate::ThreadRead {
        self.view().client_read()
    }
    pub fn state(&self) -> Result<crate::LogSnapshot, SessionError> {
        self.view().state()
    }
    pub fn goal_usage(&self) -> Result<crate::GoalUsage, SessionError> {
        self.view().goal_usage()
    }
    pub fn latest_leaf(&self, agent: AgentId) -> Option<crate::EntryId> {
        self.view().latest_leaf(agent)
    }
    pub fn owns_sub_agent(&self, n: usize) -> bool {
        self.view().owns_sub_agent(n)
    }
    pub fn find(&self, id: &crate::EntryId) -> Result<Option<crate::log::Found>, SessionError> {
        self.log.find(id)
    }
    pub fn whole(&self) -> crate::ThreadRead {
        self.view().whole()
    }
    pub fn last_seq(&self) -> u64 {
        self.log.last_seq()
    }
    pub fn is_draft(&self) -> bool {
        self.journal.id().is_none()
    }
    pub fn is_durable(&self) -> bool {
        self.log.is_durable()
    }
    pub fn len(&self) -> usize {
        self.log.len()
    }
    pub fn is_empty(&self) -> bool {
        self.log.is_empty()
    }
    pub fn session_id(&self) -> &str {
        self.log.session_id()
    }
    pub fn system_prompt(&self) -> Result<Option<String>, SessionError> {
        self.log.system_prompt()
    }
    pub fn draft_context(&self) -> Option<String> {
        if self.journal.id().is_none() {
            self.log.draft_context()
        } else {
            None
        }
    }
    pub fn turn(&self, agent: AgentId) -> TurnState {
        self.journal.turn(agent)
    }
    pub fn waiting(&self, agent: AgentId) -> WaitingList {
        self.journal.waiting(agent)
    }
    pub fn branch_read_at(
        &self,
        id: &crate::EntryId,
    ) -> Result<Option<crate::ThreadRead>, SessionError> {
        self.log.branch_read_at(id)
    }
    pub fn storage_metadata(&self) -> Result<Option<crate::SessionMetadata>, SessionError> {
        self.log.storage_metadata()
    }
    pub fn max_agent_id(&self) -> Option<usize> {
        self.log.max_agent_id()
    }
    pub fn sub_agents_with_work(&self) -> Result<Vec<crate::log::LeftSubAgent>, SessionError> {
        self.view().sub_agents_with_work()
    }
}

fn append_message(
    log: &mut crate::log::ThreadLog<'_>,
    agent: AgentId,
    message: &AgentMessage,
) -> Result<u64, SessionError> {
    Ok(log
        .append(
            agent,
            LogEntryKind::Message {
                message: message.clone(),
            },
        )?
        .seq)
}

impl SessionStore for Journal {
    fn turn_started(&self, agent: AgentId) -> StoreFuture<'_, ()> {
        Box::pin(async move {
            self.record(|log| {
                log.start_turn(agent);
                Ok(())
            })
            .await?;
            Ok(())
        })
    }

    /// Only a turn that is stored as working has an end to store. One
    /// whose last entry ended it, and one that stored nothing, leave the
    /// state as it is: a stopped agent whose next turn fails before its
    /// first entry is still stopped.
    ///
    /// A write the store refuses, after a busy database was waited out,
    /// ends the session by stopping its writer. A session
    /// that is closed for writing is ending already.
    fn turn_ended(&self, agent: AgentId, end: TurnEnd) -> StoreFuture<'_, ()> {
        Box::pin(async move {
            if self.turn(agent) != TurnState::Working {
                return Ok(());
            }
            let turn = match end {
                TurnEnd::Finished | TurnEnd::Failed => TurnState::Idle,
                TurnEnd::Cancelled => TurnState::Stopped,
            };
            let mut writer = self.writer();
            let ended = writer.set_turn_for(self.owner(agent)?.1, turn);
            if let Err(error) = &ended {
                writer.fail(format!("the end of a turn could not be stored ({error})"));
            }
            Ok(ended?)
        })
    }

    /// The message goes to the thread the main agent is on, or to the
    /// sub-agent's run on the selected branch.
    fn message<'a>(&'a self, agent: AgentId, message: &'a AgentMessage) -> StoreFuture<'a, u64> {
        Box::pin(async move {
            let stored = self.record(|log| append_message(log, agent, message));
            Ok(stored.await?)
        })
    }

    /// Reads no database, takes no log lock and waits for no write.
    fn waiting(&self, agent: AgentId) -> WaitingList {
        self.waiting(agent)
    }

    /// The item is read and its message appended under one hold of the
    /// log lock, which an edit of the input needs too. The append's
    /// transaction removes the item's row, and the item stops waiting
    /// once that commits.
    fn take_waiting(
        &self,
        agent: AgentId,
        kind: WaitingKind,
    ) -> StoreFuture<'_, Option<AgentMessage>> {
        Box::pin(async move {
            let taken = self.record(|log| {
                let Some(message) = log.next_waiting(agent, kind) else {
                    return Ok(None);
                };
                append_message(log, agent, &message)?;
                Ok(Some(message))
            });
            Ok(taken.await?)
        })
    }

    /// The run starts at the frozen context endpoint when inheriting, or
    /// the main thread's current head when fresh. Children cannot delegate,
    /// so both anchors belong to the main agent.
    fn sub_agent_start<'a>(
        &'a self,
        start: &'a SubAgentStart,
    ) -> StoreFuture<'a, aj_agent::store::SubAgentStarted> {
        Box::pin(async move {
            let started = self
                .record(|log| {
                    let parent_head = start
                        .parent_context
                        .clone()
                        .or_else(|| log.head().cloned())
                        .ok_or_else(|| {
                            SessionError::InvalidAppend(format!(
                                "the main thread has no head entry to start sub-agent {} at",
                                start.child
                            ))
                        })?;
                    let entry = log.append_subagent_spawn(
                        start.child,
                        parent_head,
                        &start.task,
                        &start.tool_name,
                        start.call_id.as_deref(),
                        start.background,
                        &start.settings,
                        start.parent_context.is_some(),
                    )?;
                    let context = if start.parent_context.is_some() {
                        log.branch(AgentId::Sub(start.child))?
                            .model_branch(AgentId::Sub(start.child))
                            .expect("committed child has a branch")
                            .agent_messages()
                    } else {
                        Vec::new()
                    };
                    Ok(aj_agent::store::SubAgentStarted {
                        seq: entry.seq,
                        context,
                    })
                })
                .await?;
            Ok(started)
        })
    }

    fn sub_agent_end<'a>(
        &'a self,
        child: usize,
        end: RunEnd<'a>,
        notification: Option<&'a AgentMessage>,
    ) -> StoreFuture<'a, ()> {
        Box::pin(async move {
            self.record(|log| {
                match end {
                    RunEnd::Reported(response) => {
                        log.append_subagent_report(child, response, notification)?;
                    }
                    RunEnd::Failed(report) => {
                        let failed = SubAgentConclusion::Failed;
                        log.append_subagent_end(child, failed, report, notification)?
                            .ok_or_else(|| {
                                let why = format!("sub-agent {child} has no run on this branch");
                                SessionError::InvalidAppend(why)
                            })?;
                    }
                }
                Ok(())
            })
            .await?;
            Ok(())
        })
    }

    fn code_mode_store<'a>(
        &'a self,
        agent: AgentId,
        writes: &'a BTreeMap<String, serde_json::Value>,
    ) -> StoreFuture<'a, u64> {
        Box::pin(async move {
            let seq = self
                .record(|log| {
                    let entry = log.append(
                        agent,
                        LogEntryKind::CodeModeStore {
                            writes: writes.clone(),
                        },
                    )?;
                    Ok(entry.seq)
                })
                .await?;
            Ok(seq)
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::log::test_support::message_entry;
    use aj_agent::message::TaskNotification;
    use std::sync::Arc;

    use aj_agent::bus::EventBus;
    use aj_agent::error::BoxError;
    use aj_agent::events::{
        AgentEvent, AgentId, AgentSettings, CompactionReason, SubAgentConclusion,
    };
    use aj_agent::message::AgentMessage;
    use aj_agent::store::{SessionStore, SubAgentStart, TurnEnd};
    use aj_agent::tool::ToolDetails;
    use aj_models::types::{
        AssistantContent, AssistantMessage, Message, TextContent, ToolResultMessage, UserMessage,
    };
    use tempfile::TempDir;
    use tokio::sync::Mutex as TokioMutex;

    use super::{Committed, Journal};
    use crate::log::{
        LogEntry, LogEntryKind, SessionLog, SessionSettings,
        test_support::{fail_sqlite_commits, lock_database},
    };
    use crate::persistence::ProjectSessions;

    /// A journal and the bus it forwards, driven the way an agent drives
    /// them: store what is durable, announce what is not.
    struct TestAgent {
        journal: Journal,
        bus: EventBus,
    }

    impl TestAgent {
        fn new(log: &Arc<TokioMutex<SessionLog>>) -> Self {
            let journal = Journal::new(Arc::clone(log));
            let bus = EventBus::new();
            journal.forward(&bus.subscriptions());
            Self { journal, bus }
        }

        async fn message(&self, agent_id: AgentId, message: AgentMessage) -> Result<u64, BoxError> {
            self.journal.message(agent_id, &message).await
        }

        async fn start(&self, start: SubAgentStart) -> Result<u64, BoxError> {
            self.journal
                .sub_agent_start(&start)
                .await
                .map(|started| started.seq)
        }
    }

    /// Set up a temp sessions dir + a fresh log with a frozen system
    /// prompt root.
    fn fresh_log() -> (TempDir, Arc<TokioMutex<SessionLog>>) {
        let dir = TempDir::new().expect("temp dir");
        let persistence = ProjectSessions::new(dir.path().join("sessions"));
        let mut log = SessionLog::create(&persistence).expect("create log");
        log.set_system_prompt("test system prompt".to_string())
            .expect("set system prompt");
        (dir, Arc::new(TokioMutex::new(log)))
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

    fn tool_result(id: &str, name: &str, body: &str) -> AgentMessage {
        AgentMessage::wire(Message::ToolResult(ToolResultMessage::text(
            id, name, body, false,
        )))
    }

    #[tokio::test]
    async fn bound_branches_interleave_without_moving_ownership() {
        use aj_agent::message::{TaskNotificationKind, TaskOutcome};
        use aj_agent::queue::{PendingKind, QueueEdit, WaitingKind};
        use aj_models::types::UserContent;
        let (_dir, log) = fresh_log();
        let journal = Journal::new(Arc::clone(&log));
        journal
            .message(AgentId::Main, &user_msg("shared history"))
            .await
            .unwrap();
        let (original_id, fork_point) = {
            let log = log.lock().await;
            (
                log.current_branch_id().unwrap(),
                log.head().cloned().unwrap(),
            )
        };
        let original = journal.branch(original_id).await.unwrap();
        let fork = journal
            .fork_branch(
                &fork_point,
                vec![LogEntryKind::Message {
                    message: user_msg("fork prompt"),
                }],
                None,
            )
            .await
            .unwrap();
        assert_ne!(
            original.id(),
            fork.id(),
            "forking at the tip creates a new owner"
        );
        let mut stream = journal.stream();
        let mut fork_stream = fork.stream();
        let original_message = user_msg("only original");
        let fork_message = user_msg("only fork");
        let (a, b) = tokio::join!(
            original.message(AgentId::Main, &original_message),
            fork.message(AgentId::Main, &fork_message)
        );
        let a = a.unwrap();
        let b = b.unwrap();
        assert_ne!(a, b);
        let published = [
            stream.recv().await.unwrap(),
            fork_stream.recv().await.unwrap(),
        ];
        for (expected, item) in [a, b].into_iter().zip(published) {
            let Committed::Entries(entries, _) = item else {
                panic!("stored entries")
            };
            let original_visible = original.lock().await.visible_entries(&entries);
            let fork_visible = fork.lock().await.visible_entries(&entries);
            assert_eq!(
                original_visible.entries.len() + fork_visible.entries.len(),
                entries.entries.len()
            );
            for visible in original_visible.entries {
                assert_eq!(visible.thread, original_id);
            }
            for visible in fork_visible.entries {
                assert_eq!(Some(visible.thread), fork.id());
            }
            assert_eq!(entries.last_seq(), Some(expected));
        }
        assert_eq!(log.lock().await.last_seq(), a.max(b));
        original
            .set_turn(AgentId::Main, crate::TurnState::Stopped)
            .unwrap();
        assert_eq!(fork.turn(AgentId::Main), crate::TurnState::Working);
        assert_eq!(original.turn(AgentId::Main), crate::TurnState::Stopped);
        fork.set_turn(AgentId::Main, crate::TurnState::Idle)
            .unwrap();
        assert_eq!(original.turn(AgentId::Main), crate::TurnState::Stopped);
        assert_eq!(fork.turn(AgentId::Main), crate::TurnState::Idle);
        let notice = AgentMessage::task_notification(TaskNotification::new(
            "original task".into(),
            TaskNotificationKind::Bash,
            TaskOutcome::Succeeded,
            "original completion".into(),
        ));
        original.finish_task(999, AgentId::Main, &notice).unwrap();
        assert_eq!(original.waiting(AgentId::Main).notifications(), 1);
        assert!(fork.waiting(AgentId::Main).is_empty());
        let prompt = [UserContent::text("fork queued")];
        fork.edit_input(AgentId::Main, QueueEdit::FollowUp(&prompt))
            .await
            .unwrap();
        assert!(original.waiting(AgentId::Main).input().is_none());
        let taken = fork
            .take_waiting(AgentId::Main, WaitingKind::Input(PendingKind::FollowUp))
            .await
            .unwrap()
            .unwrap();
        assert!(format!("{taken:?}").contains("fork queued"));
        let original_view = original
            .record(|branch| branch.branch(AgentId::Main))
            .await
            .unwrap();
        let fork_view = fork
            .record(|branch| branch.branch(AgentId::Main))
            .await
            .unwrap();
        let original_json = serde_json::to_string(&original_view.entries_in_order()).unwrap();
        let fork_json = serde_json::to_string(&fork_view.entries_in_order()).unwrap();
        assert!(original_json.contains("only original"));
        assert!(!original_json.contains("only fork"));
        assert!(fork_json.contains("only fork"));
        assert!(!fork_json.contains("only original"));
        assert_eq!(log.lock().await.current_branch_id(), Some(original_id));
    }

    #[tokio::test]
    async fn bound_child_reports_reach_only_the_spawning_branch() {
        use aj_agent::message::{TaskNotificationKind, TaskOutcome};
        let (_dir, log) = fresh_log();
        let journal = Journal::new(Arc::clone(&log));
        journal
            .message(AgentId::Main, &user_msg("original"))
            .await
            .unwrap();
        let (id, point) = {
            let log = log.lock().await;
            (
                log.current_branch_id().unwrap(),
                log.head().cloned().unwrap(),
            )
        };
        let original = journal.branch(id).await.unwrap();
        original
            .sub_agent_start(&SubAgentStart {
                parent_context: None,
                child: 1,
                task: "owned child".into(),
                tool_name: "agent".into(),
                call_id: None,
                background: true,
                settings: sub_start(1, "child").settings,
            })
            .await
            .unwrap();
        let fork = journal
            .fork_branch(
                &point,
                vec![LogEntryKind::Message {
                    message: user_msg("independent fork"),
                }],
                None,
            )
            .await
            .unwrap();
        assert!(
            fork.message(AgentId::Sub(1), &user_msg("not my child"))
                .await
                .is_err()
        );
        let notification = AgentMessage::task_notification(TaskNotification::new(
            "child".into(),
            TaskNotificationKind::Agent,
            TaskOutcome::Succeeded,
            "owned result".into(),
        ));
        let before = fork.lock().await.client_read();
        let cursor = before.last_seq();
        let activity = fork.activity_at(cursor);
        let mut stream = journal.stream();
        original
            .sub_agent_end(
                1,
                aj_agent::store::RunEnd::Failed("child failed"),
                Some(&notification),
            )
            .await
            .unwrap();
        // A live inherited result advances a cursor, never the fork's
        // own activity. A read planned before that commit stays frozen.
        let after = fork.lock().await.client_read();
        let delta = after.block(Some(cursor)).unwrap();
        assert_eq!(delta.entries.entries.len(), 1);
        assert!(delta.entries.entries[0].seq > cursor);
        assert_eq!(fork.activity_at(delta.last_seq), activity);
        assert!(
            before
                .block(Some(cursor))
                .unwrap()
                .entries
                .entries
                .is_empty()
        );
        fork.message(AgentId::Main, &user_msg("next"))
            .await
            .unwrap();
        let tail = fork.lock().await.client_read().block(Some(cursor)).unwrap();
        assert_eq!(tail.entries.entries.len(), 2);
        assert_eq!(tail.entries.entries[0].seq, delta.entries.entries[0].seq);
        assert_eq!(fork.activity_at(tail.last_seq), activity + 1);
        assert_eq!(original.waiting(AgentId::Main).notifications(), 1);
        assert!(fork.waiting(AgentId::Main).is_empty());
        let Committed::Entries(entries, _) = stream.recv().await.unwrap() else {
            panic!("child conclusion is committed");
        };
        assert!(
            !original
                .lock()
                .await
                .visible_entries(&entries)
                .entries
                .is_empty()
        );
        assert!(
            !fork
                .lock()
                .await
                .visible_entries(&entries)
                .entries
                .is_empty(),
            "inherited child history stays visible without transferring its notification"
        );
    }

    #[tokio::test]
    async fn session_draft_names_wait_for_the_first_prompt() {
        let (dir, log) = fresh_log();
        let persistence = ProjectSessions::new(dir.path().join("sessions"));
        let journal = Journal::new(Arc::clone(&log));
        journal
            .record(|branch| branch.set_tag(Some("draft Main")))
            .await
            .unwrap();
        assert!(!log.lock().await.is_durable());
        journal
            .record(|branch| branch.set_tag(Some("group")))
            .await
            .unwrap();
        assert_eq!(journal.id(), None);
        assert!(!log.lock().await.is_durable());
        journal
            .message(AgentId::Main, &user_msg("first prompt"))
            .await
            .unwrap();
        let session = journal.lock().await.session_id().to_owned();
        assert_eq!(
            persistence.read_tag(&session).unwrap().as_deref(),
            Some("group")
        );
        assert_eq!(
            persistence
                .read_branch_tag(&session, journal.id().unwrap())
                .unwrap()
                .as_deref(),
            Some("group")
        );
    }

    fn fork_prompt() -> Option<aj_agent::queue::Waiting> {
        Some(aj_agent::queue::Waiting::Input(
            aj_agent::queue::PendingKind::FollowUp,
            aj_agent::queue::PendingInput::new(vec![aj_models::types::UserContent::text(
                "fork prompt",
            )]),
        ))
    }

    #[tokio::test]
    async fn cold_reads_address_queued_branches_without_recovering_them() {
        let (dir, log) = fresh_log();
        let persistence = ProjectSessions::new(dir.path().join("sessions"));
        let journal = Journal::new(Arc::clone(&log));
        journal
            .record(|log| log.set_tag(Some("group")))
            .await
            .unwrap();
        assert_eq!(journal.id(), None);
        journal
            .message(AgentId::Main, &user_msg("first prompt"))
            .await
            .unwrap();
        let root = journal.id().unwrap();
        let session = journal.lock().await.session_id().to_owned();
        assert_eq!(
            persistence.read_tag(&session).unwrap().as_deref(),
            Some("group")
        );
        assert_eq!(
            persistence
                .read_branch_tag(&session, root)
                .unwrap()
                .as_deref(),
            Some("group")
        );
        journal
            .message(AgentId::Main, &user_msg("shared"))
            .await
            .unwrap();
        let at = journal.lock().await.head().cloned().unwrap();
        let fork = journal
            .fork_branch(&at, vec![], fork_prompt())
            .await
            .unwrap();
        journal
            .message(AgentId::Main, &user_msg("source only"))
            .await
            .unwrap();
        journal.close();
        let before = persistence.committed_writes();
        let read = crate::ThreadRead::of_stored_branch(&persistence, &session, fork.id().unwrap())
            .unwrap()
            .read()
            .unwrap();
        let shown = serde_json::to_string(&read.entries_in_order()).unwrap();
        assert!(shown.contains("shared"));
        assert!(!shown.contains("source only"));
        assert!(
            crate::ThreadRead::of_stored_branch(
                &persistence,
                &session,
                crate::ThreadId::from_u128(u128::MAX)
            )
            .is_err()
        );
        assert_eq!(
            persistence.committed_writes(),
            before,
            "cold planning and reading write nothing"
        );
    }

    #[tokio::test]
    async fn a_fork_requires_an_action_and_can_be_named_after_creation() {
        let (_dir, log) = fresh_log();
        let journal = Journal::new(Arc::clone(&log));
        journal
            .message(AgentId::Main, &user_msg("original"))
            .await
            .unwrap();
        let (point, count) = {
            let log = log.lock().await;
            (log.head().cloned().unwrap(), log.last_seq())
        };
        let branches = log.lock().await.branch_ids();
        assert!(journal.fork_branch(&point, vec![], None).await.is_err());
        assert_eq!(log.lock().await.branch_ids(), branches);
        let fork = journal
            .fork_branch(&point, vec![], fork_prompt())
            .await
            .unwrap();
        fork.record(|branch| branch.set_tag(Some("alternative")))
            .await
            .unwrap();
        assert_eq!(log.lock().await.last_seq(), count);
        let snapshot = fork
            .record(|branch| branch.branch(AgentId::Main))
            .await
            .unwrap();
        assert!(
            serde_json::to_string(&snapshot.entries_in_order())
                .unwrap()
                .contains("original")
        );
        fork.message(AgentId::Main, &user_msg("first fork prompt"))
            .await
            .unwrap();
        assert!(fork.turn(AgentId::Main) == crate::TurnState::Working);
        let before = log.lock().await.branch_ids();
        assert!(
            fork.record(|branch| branch.set_tag(Some("bad\nname")))
                .await
                .is_err()
        );
        assert_eq!(log.lock().await.branch_ids(), before);
    }

    #[tokio::test]
    async fn branch_subscribers_receive_only_their_commits_before_writes_return() {
        let (_dir, log) = fresh_log();
        let original = Journal::new(Arc::clone(&log));
        let mut a = original.stream();
        let mut another_a = original.subscribe();
        original
            .message(AgentId::Main, &user_msg("root"))
            .await
            .unwrap();
        let first = a.try_recv().unwrap();
        let Committed::Entries(first, _) = first else {
            panic!("root commit");
        };
        let Committed::Entries(copy, _) = another_a.try_recv().unwrap() else {
            panic!("same root commit");
        };
        assert_eq!(first.last_seq(), copy.last_seq());
        let point = original.lock().await.head().cloned().unwrap();
        let fork = original
            .fork_branch(&point, vec![], fork_prompt())
            .await
            .unwrap();
        let mut b = fork.stream();
        let notice = || AgentEvent::Notice {
            agent_id: AgentId::Main,
            text: "notice".into(),
        };
        original.announce(notice());
        assert!(
            matches!(a.try_recv().unwrap(), Committed::ThreadEvent { branch, .. } if Some(branch) == original.id())
        );
        assert!(
            matches!(another_a.try_recv().unwrap(), Committed::ThreadEvent { branch, .. } if Some(branch) == original.id())
        );
        assert!(b.try_recv().is_err());
        fork.announce(notice());
        assert!(
            matches!(b.try_recv().unwrap(), Committed::ThreadEvent { branch, .. } if Some(branch) == fork.id())
        );
        assert!(a.try_recv().is_err());
        assert!(another_a.try_recv().is_err());
        let seq = fork
            .message(AgentId::Main, &user_msg("fork work"))
            .await
            .unwrap();
        assert!(
            matches!(b.try_recv().unwrap(), Committed::Entries(entries, _) if entries.last_seq() == Some(seq))
        );
        assert!(a.try_recv().is_err());
        assert!(another_a.try_recv().is_err());
    }

    #[tokio::test]
    async fn refused_fork_first_action_leaves_no_thread_or_publication() {
        let (_dir, log) = fresh_log();
        let journal = Journal::new(Arc::clone(&log));
        let prompt = user_msg("source");
        journal.message(AgentId::Main, &prompt).await.unwrap();
        let (at, count, branches, session) = {
            let log = log.lock().await;
            (
                log.head().cloned().unwrap(),
                log.last_seq(),
                log.branch_ids(),
                log.session_id().to_owned(),
            )
        };
        let mut stream = journal.stream();
        for entry in [
            LogEntryKind::EnvChange {
                env: [("".to_owned(), "invalid".to_owned())].into(),
            },
            LogEntryKind::Message { message: prompt },
        ] {
            assert!(matches!(
                journal.fork_branch(&at, vec![entry], None).await,
                Err(crate::SessionError::InvalidAppend(_))
            ));
        }
        crate::log::test_support::fail_sqlite_commits(&mut *log.lock().await);
        assert!(
            journal
                .fork_branch(
                    &at,
                    vec![LogEntryKind::Message {
                        message: user_msg("refused fork")
                    }],
                    None,
                )
                .await
                .is_err()
        );
        assert_eq!(log.lock().await.last_seq(), count);
        assert_eq!(log.lock().await.branch_ids(), branches);
        assert_eq!(
            journal
                .writer()
                .writable()
                .unwrap()
                .branches(&session)
                .unwrap()
                .len(),
            branches.len()
        );
        assert!(stream.try_recv().is_err());
        assert!(
            !journal.is_closed(),
            "a refused draft action does not fuse the source writer"
        );
    }

    #[tokio::test]
    async fn a_closed_journal_refuses_a_commit_that_was_waiting_for_the_log() {
        let (_dir, log) = fresh_log();
        let journal = Journal::new(Arc::clone(&log));
        let held = log.lock().await;
        let initial_len = held.len();

        let waiting = {
            let journal = journal.clone();
            tokio::spawn(async move {
                journal
                    .message(AgentId::Main, &user_msg("waiting for the log"))
                    .await
                    .map_err(|error| error.to_string())
            })
        };
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
        // Close does not wait for the log, which is still held.
        journal.close();
        drop(held);

        waiting
            .await
            .expect("commit task")
            .expect_err("a closed journal refuses the commit");
        assert_eq!(log.lock().await.len(), initial_len);
    }

    #[tokio::test]
    async fn a_failed_commit_signals_the_owner_after_fusing_the_shared_log() {
        let (_dir, log) = fresh_log();
        {
            let mut guard = log.lock().await;
            guard
                .append(AgentId::Main, message_entry(user_msg("materialize")))
                .expect("initial punctuation");
        }
        fail_sqlite_commits(&mut *log.lock().await);
        let (failure_signal, mut failures) = tokio::sync::oneshot::channel();
        log.lock().await.install_failure_signal(failure_signal);
        let (sibling_signal, mut sibling_failures) = tokio::sync::oneshot::channel();
        log.lock().await.install_failure_signal(sibling_signal);
        let journal = Journal::new(Arc::clone(&log));
        let _events = journal.stream();
        let message = user_msg("fails partially");

        journal
            .message(AgentId::Main, &message)
            .await
            .expect_err("first append fails");
        let reported = failures.try_recv().expect("first failure signal");
        assert_eq!(
            sibling_failures.try_recv().expect("every branch is told"),
            reported
        );
        let fused = log
            .lock()
            .await
            .write_failure()
            .expect("log fused before listener returned");
        assert_eq!(
            reported, fused,
            "the signal carries the log's exact first failure"
        );

        journal
            .message(AgentId::Main, &message)
            .await
            .expect_err("later append sees the fuse");
        assert_eq!(
            log.lock().await.write_failure(),
            Some(fused.clone()),
            "the first failure stays the log's failure"
        );
    }

    /// What waits for an agent and the state of a turn are answered from
    /// memory while a write holds the session's connection.
    #[tokio::test]
    async fn what_waits_and_a_turn_state_are_read_while_the_connection_is_held() {
        let (_dir, log) = fresh_log();
        {
            let mut guard = log.lock().await;
            guard
                .append(AgentId::Main, message_entry(user_msg("stored")))
                .expect("store the session");
        }
        let journal = Journal::new(Arc::clone(&log));
        let text = [aj_models::types::UserContent::text("queued")];
        let edit = aj_agent::queue::QueueEdit::FollowUp(&text);
        journal.edit_input(AgentId::Main, edit).await.expect("save");

        let writing = journal.inner.writer.lock().expect("the connection");
        let (answer, answered) = std::sync::mpsc::channel();
        let reader = journal.clone();
        std::thread::spawn(move || {
            let main = AgentId::Main;
            let waiting = (
                reader.waiting(main).iter().count(),
                reader.all_waiting().len(),
            );
            let read = (
                waiting,
                reader.turn(main),
                reader.working_subs(),
                reader.waiting(main).notifications(),
            );
            let _ = answer.send(read);
        });
        // A reader that waited for the connection would never answer.
        let read = answered.recv_timeout(std::time::Duration::from_secs(30));
        drop(writing);
        let expected = ((1, 1), crate::TurnState::Working, Vec::new(), 0);
        assert_eq!(read.expect("the reads answered"), expected);
    }

    #[tokio::test]
    async fn a_commit_still_busy_after_the_wait_fails_and_leaves_the_log_writable() {
        let (_dir, log) = fresh_log();
        let (failure_signal, mut failures) = tokio::sync::oneshot::channel();
        let other = {
            let mut guard = log.lock().await;
            guard
                .append(AgentId::Main, message_entry(user_msg("stored")))
                .expect("store the session");
            guard.install_failure_signal(failure_signal);
            let short = std::time::Duration::from_millis(10);
            guard.set_busy_wait(short).expect("shorten the wait");
            lock_database(&guard)
        };
        let journal = Journal::new(Arc::clone(&log));
        let mut events = journal.stream();
        let refused = journal
            .message(AgentId::Main, &user_msg("refused"))
            .await
            .expect_err("still busy");
        let refused = refused
            .downcast_ref::<crate::SessionError>()
            .expect("the log's own error");
        assert!(refused.is_busy(), "{refused}");
        // Nothing was written or published, and the session goes on.
        assert!(events.try_recv().is_err());
        assert!(failures.try_recv().is_err(), "a busy store ended the log");
        {
            let guard = log.lock().await;
            assert!(guard.write_failure().is_none());
            assert_eq!(guard.last_seq(), 2);
        }

        other.execute_batch("COMMIT").expect("release the lock");
        journal
            .message(AgentId::Main, &user_msg("accepted"))
            .await
            .expect("a later commit lands");
        assert_eq!(log.lock().await.last_seq(), 3);
    }

    #[tokio::test]
    async fn code_mode_store_append_failures_fuse_without_forwarding() {
        let (_dir, log) = fresh_log();
        // A stored session: a refused creation only fails its action.
        let seeded = {
            let mut guard = log.lock().await;
            let seeded = guard.append(AgentId::Main, message_entry(user_msg("hi")));
            fail_sqlite_commits(&mut guard);
            seeded.expect("user msg").id
        };
        let journal = Journal::new(Arc::clone(&log));
        let mut events = journal.stream();
        let writes = [("key".into(), serde_json::json!("value"))].into();
        journal
            .code_mode_store(AgentId::Main, &writes)
            .await
            .expect_err("commit must await durability");
        assert!(
            events.try_recv().is_err(),
            "failed commit must not be forwarded"
        );
        let guard = log.lock().await;
        let fused = guard.write_failure().expect("the log fused");
        assert_eq!(
            guard.head(),
            Some(&seeded),
            "failed append must not advance the branch"
        );
        drop(guard);
        journal
            .code_mode_store(AgentId::Main, &writes)
            .await
            .expect_err("fused");
        assert_eq!(log.lock().await.write_failure(), Some(fused.clone()));
    }

    fn count_string(value: &serde_json::Value, target: &str) -> usize {
        match value {
            serde_json::Value::String(text) => usize::from(text == target),
            serde_json::Value::Array(values) => {
                values.iter().map(|value| count_string(value, target)).sum()
            }
            serde_json::Value::Object(object) => object
                .values()
                .map(|value| count_string(value, target))
                .sum(),
            _ => 0,
        }
    }

    /// The start of a sub-agent run carrying a representative bundle
    /// identity.
    fn sub_start(n: usize, task: &str) -> SubAgentStart {
        SubAgentStart {
            parent_context: None,
            child: n,
            task: task.to_string(),
            tool_name: "agent".into(),
            call_id: Some("call-spawn".into()),
            background: false,
            settings: AgentSettings {
                context_window: 0,
                provider: "anthropic".to_string(),
                model_id: "claude-x".to_string(),
                thinking: "medium".to_string(),
                thinking_display: String::new(),
                speed: "standard".to_string(),
                verbosity: "default".to_string(),
            },
        }
    }

    /// The start of a turn stores nothing. The turn's entries store its
    /// state with themselves, so a reopen finds a turn its process did
    /// not end.
    #[tokio::test]
    async fn a_turn_is_stored_by_its_entries_and_not_by_its_start() {
        let (dir, log) = fresh_log();
        let agent = TestAgent::new(&log);
        let turns = &agent.journal;
        let store = |message| async { agent.message(AgentId::Main, message).await.expect("store") };
        agent
            .journal
            .turn_started(AgentId::Main)
            .await
            .expect("start the turn");
        assert_eq!(turns.turn(AgentId::Main), crate::TurnState::Idle);
        store(user_msg("hi")).await;
        assert_eq!(turns.turn(AgentId::Main), crate::TurnState::Working);

        let session_id = log.lock().await.session_id().to_owned();
        let persistence = ProjectSessions::new(dir.path().join("sessions"));
        let rival = SessionLog::resume(&persistence, &session_id).expect("resume");
        let found = rival.turn(AgentId::Main);
        assert_eq!(found, crate::TurnState::Interrupted);
        drop(rival);

        store(assistant_text("hello")).await;
        assert_eq!(turns.turn(AgentId::Main), crate::TurnState::Idle);
        let rival = SessionLog::resume(&persistence, &session_id).expect("resume");
        assert_eq!(rival.turn(AgentId::Main), crate::TurnState::Idle);
    }

    /// A cancelled turn leaves its agent stopped: with its aborted
    /// message where it has one, by its agent's word otherwise. A reopen
    /// finds the agent stopped. Only a turn that is open has an end to
    /// store, so a turn that stored nothing leaves a stopped agent
    /// stopped.
    #[tokio::test]
    async fn a_cancelled_turn_leaves_its_agent_stopped() {
        use crate::TurnState::{Idle, Stopped, Working};
        let (dir, log) = fresh_log();
        let agent = TestAgent::new(&log);
        let turns = &agent.journal;
        let main = AgentId::Main;
        let store = |message| async { agent.message(main, message).await.expect("store") };
        let ended = |end| async move { turns.turn_ended(main, end).await.expect("end") };
        let session_id = log.lock().await.session_id().to_owned();
        let persistence = ProjectSessions::new(dir.path().join("sessions"));
        let reopened = || {
            let rival = SessionLog::resume(&persistence, &session_id).expect("resume");
            rival.turn(main)
        };

        // The aborted message stores the state in its own commit.
        store(user_msg("hi")).await;
        let mut aborted = AssistantMessage::empty();
        aborted.stop_reason = aj_models::types::StopReason::Aborted;
        store(AgentMessage::wire(Message::Assistant(aborted))).await;
        assert_eq!((turns.turn(main), reopened()), (Stopped, Stopped));
        ended(TurnEnd::Cancelled).await;
        assert_eq!((turns.turn(main), reopened()), (Stopped, Stopped));

        // A turn that failed before it stored anything ended nothing.
        ended(TurnEnd::Failed).await;
        assert_eq!((turns.turn(main), reopened()), (Stopped, Stopped));

        // A cancel while tools ran stores no aborted message.
        store(user_msg("again")).await;
        assert_eq!(turns.turn(main), Working);
        ended(TurnEnd::Cancelled).await;
        assert_eq!((turns.turn(main), reopened()), (Stopped, Stopped));

        // A failed turn leaves its agent idle, and so does a finished one.
        store(user_msg("once more")).await;
        ended(TurnEnd::Failed).await;
        assert_eq!((turns.turn(main), reopened()), (Idle, Idle));

        // A failed compaction stops the agent with its record.
        let reason = CompactionReason::Threshold;
        let failed = turns.compaction_failed(main, reason, 9, "no summary");
        failed.await.expect("store the failure");
        assert_eq!((turns.turn(main), reopened()), (Stopped, Stopped));
    }

    /// A run's end record leaves its agent idle when the run completed
    /// and stopped when it did not.
    #[tokio::test]
    async fn a_run_that_ended_failed_leaves_its_agent_stopped() {
        let (_dir, log) = fresh_log();
        let agent = TestAgent::new(&log);
        agent.message(AgentId::Main, user_msg("go")).await.unwrap();
        let turns = &agent.journal;
        let cases = [
            (1, SubAgentConclusion::Completed, crate::TurnState::Idle),
            (2, SubAgentConclusion::Truncated, crate::TurnState::Idle),
            (3, SubAgentConclusion::Failed, crate::TurnState::Stopped),
        ];
        for (n, conclusion, expected) in cases {
            agent.start(sub_start(n, "task")).await.expect("start");
            assert_eq!(turns.turn(AgentId::Sub(n)), crate::TurnState::Working);
            let ended = |log: &mut crate::log::ThreadLog<'_>| {
                let ended = log.append_subagent_end(n, conclusion, "report", None)?;
                Ok(ended.map(drop))
            };
            turns.record(ended).await.expect("end the run");
            assert_eq!(turns.turn(AgentId::Sub(n)), expected, "{conclusion:?}");
        }
    }

    /// The end of a turn that the store refuses ends the session, as a
    /// failed write of an entry does: the log takes no more writes and
    /// its owner is told.
    #[tokio::test]
    async fn a_turn_end_the_store_refuses_ends_the_session() {
        let (dir, log) = fresh_log();
        let agent = TestAgent::new(&log);
        let main = AgentId::Main;
        agent.message(main, user_msg("hi")).await.expect("store");
        let (failure_signal, mut failures) = tokio::sync::oneshot::channel();
        log.lock().await.install_failure_signal(failure_signal);
        let persistence = ProjectSessions::new(dir.path().join("sessions"));
        persistence.refuse_sqlite_turn_end_writes(true);

        // A terminal write and its failure fence need no async log lock.
        let mut guard = log.lock().await;
        let ended = tokio::select! {
            biased;
            ended = agent.journal.turn_ended(main, TurnEnd::Failed) => ended,
            _ = std::future::ready(()) => panic!("turn end waited for the log lock"),
        };
        let error = ended.expect_err("the end is refused").to_string();
        persistence.refuse_sqlite_turn_end_writes(false);
        // Before the host handles the failure notice, every writer is stopped.
        assert!(agent.journal.is_closed());
        let first = guard.write_failure().expect("writer stopped");
        for refused in [
            guard.set_tag(Some("after-failure")),
            agent.journal.set_turn(main, crate::TurnState::Idle),
            agent.journal.allocate_task().map(drop),
        ] {
            assert_eq!(refused.unwrap_err().persistence_failure(), Some(&first));
        }
        agent.journal.close();
        assert_eq!(guard.write_failure(), Some(first));
        drop(guard);
        assert!(error.contains("injected turn write failure"), "{error}");
        assert_eq!(agent.journal.turn(main), crate::TurnState::Working);
        let failure = failures.try_recv().expect("the owner is told");
        assert!(failure.to_string().contains("the end of a turn"));
        let refused = agent.message(main, user_msg("more")).await;
        refused.expect_err("the log takes no more writes");
    }

    #[tokio::test]
    async fn assistant_account_reaches_the_durable_log() {
        let (dir, log) = fresh_log();
        {
            let mut log_guard = log.lock().await;
            log_guard
                .append(AgentId::Main, message_entry(user_msg("hi")))
                .expect("user msg");
        }
        let agent = TestAgent::new(&log);
        let mut assistant = AssistantMessage::empty();
        assistant.content = vec![AssistantContent::Text(TextContent {
            text: "hello".to_string(),
            text_signature: None,
        })];
        assistant.account = Some("work".to_string());

        agent
            .message(
                AgentId::Main,
                AgentMessage::wire(Message::Assistant(assistant)),
            )
            .await
            .expect("emit");

        let log_guard = log.lock().await;
        let head = log_guard
            .latest_leaf(AgentId::Main)
            .expect("main-thread head exists");
        let convo = log_guard.all().linearize(&head, AgentId::Main);
        let Some(Message::Assistant(message)) = convo.messages(TaskNotification::as_stored).pop()
        else {
            panic!("expected assistant message");
        };
        assert_eq!(message.account.as_deref(), Some("work"));

        // The message is committed when the store call returns. Reading
        // the stored entry pins the durable field name rather than only
        // the value in memory.
        let records = ProjectSessions::new(dir.path().join("sessions"))
            .read_entries(log_guard.session_id())
            .expect("read the stored session");
        let jsonl = serde_json::to_string(&records).expect("records serialize");
        assert!(
            jsonl.contains(r#""account":"work""#),
            "the persisted assistant record must carry the account key: {jsonl}"
        );
    }

    #[tokio::test]
    async fn a_stored_message_is_compacted_and_resolves_to_its_full_details() {
        let (dir, log) = fresh_log();
        let body = "unique tool result body\n".repeat(30);
        let mut result = ToolResultMessage::text("tu-1", "read_file", &body, false);
        result.details = Some(
            serde_json::to_value(ToolDetails::Text {
                summary: "read_file large.txt".to_string(),
                body: body.clone(),
            })
            .expect("serialize details"),
        );
        let journal = Journal::new(Arc::clone(&log));
        let mut events = journal.stream();
        journal
            .message(
                AgentId::Main,
                &AgentMessage::wire(Message::ToolResult(result)),
            )
            .await
            .expect("store the tool result");

        let session = log.lock().await.session_id().to_owned();
        let tool_entry = ProjectSessions::new(dir.path().join("sessions"))
            .read_entries(&session)
            .expect("read the stored session")
            .iter()
            .map(|entry| serde_json::to_value(entry).expect("entry JSON"))
            .find(|entry| entry["message"]["role"] == "tool_result")
            .expect("tool result entry");
        let persisted = &tool_entry["message"]["details"];
        assert_eq!(persisted["kind"], "text");
        assert_eq!(persisted["summary"], "read_file large.txt");
        assert_eq!(persisted["body_ref"]["source"], "content_text");
        assert_eq!(persisted["body_ref"]["append_newline"], false);
        assert!(persisted.get("body").is_none());
        assert_eq!(
            count_string(&tool_entry, &body),
            1,
            "body stored only in content"
        );

        // The entry a client is given holds the body once too, and
        // resolves to the full details.
        let published = drain(&mut events);
        let resolved = published.iter().find_map(|sent| match sent {
            Sent::Entry(_, entry) => match &entry.entry {
                LogEntryKind::Message { message } => match message.as_stored_wire() {
                    Some(Message::ToolResult(result)) => {
                        crate::resolve_tool_details(result.details.as_ref()?, &result.content)
                    }
                    _ => None,
                },
                _ => None,
            },
            Sent::Event(_) => None,
        });
        assert!(
            matches!(&resolved, Some(ToolDetails::Text { body: full, .. }) if *full == body),
            "the entry a client is given resolves to full details: {resolved:?}",
        );
    }

    #[tokio::test]
    async fn sub_agent_start_writes_spawn_entry_anchored_at_parent_head() {
        // `SubAgentStart` must immediately seed the sub thread with
        // one `SubAgentSpawn` entry anchored at the parent's
        // `latest_leaf`; the sub-agent's first `MessageEnd` then
        // chains onto it.
        let (dir, log) = fresh_log();
        let parent_anchor = {
            let mut log_guard = log.lock().await;
            log_guard
                .append(AgentId::Main, message_entry(user_msg("hi")))
                .expect("u");
            log_guard
                .append(AgentId::Main, message_entry(assistant_text("ack")))
                .expect("a");
            log_guard
                .latest_leaf(AgentId::Main)
                .expect("parent anchor exists")
        };

        let agent = TestAgent::new(&log);

        let mut start = sub_start(1, "do thing");
        start.tool_name = "oracle".into();
        agent.start(start).await.expect("store the start");

        agent
            .message(AgentId::Sub(1), user_msg("do it"))
            .await
            .expect("emit user");

        agent
            .message(AgentId::Sub(1), assistant_text("done"))
            .await
            .expect("emit assistant");

        let session_id = log.lock().await.session_id().to_string();
        let persistence = ProjectSessions::new(dir.path().join("sessions"));
        let resumed = SessionLog::resume(&persistence, &session_id).expect("resume");
        let sub_head = resumed
            .latest_leaf(AgentId::Sub(1))
            .expect("sub-agent thread head exists");
        let convo = resumed.all().linearize(&sub_head, AgentId::Sub(1));
        let entries: Vec<_> = convo.entries().to_vec();
        // One spawn entry followed by the two messages.
        assert_eq!(entries.len(), 3, "got entries: {entries:#?}");
        match &entries[0].entry {
            LogEntryKind::SubAgentSpawn {
                task,
                tool_name,
                settings,
                ..
            } => {
                assert_eq!(task, "do thing");
                assert_eq!(tool_name, "oracle");
                assert_eq!(settings.provider, "anthropic");
                assert_eq!(settings.model_id, "claude-x");
                assert_eq!(settings.thinking, "medium");
                assert_eq!(settings.speed, "standard");
            }
            other => panic!("expected SubAgentSpawn, got {other:?}"),
        }
        assert_eq!(entries[0].parent_id.as_ref(), Some(&parent_anchor));
        // The first message chains onto the spawn entry.
        assert_eq!(entries[1].parent_id.as_ref(), Some(&entries[0].id));
        assert!(matches!(entries[1].entry, LogEntryKind::Message { .. }));
        assert_eq!(entries[2].parent_id.as_ref(), Some(&entries[1].id));
    }

    #[tokio::test]
    async fn sub_agent_end_records_how_the_run_ended() {
        let (dir, log) = fresh_log();
        let persistence = ProjectSessions::new(dir.path().join("sessions"));
        let agent = TestAgent::new(&log);
        agent.message(AgentId::Main, user_msg("hi")).await.unwrap();
        agent.start(sub_start(1, "do thing")).await.unwrap();
        let end = |child, report, notice| {
            let failed = aj_agent::store::RunEnd::Failed(report);
            agent.journal.sub_agent_end(child, failed, Some(notice))
        };
        agent
            .message(AgentId::Sub(1), assistant_text("partial"))
            .await
            .expect("emit assistant");

        let notice = aj_agent::interrupted_run_notice(1);
        let before = persistence.committed_writes();
        end(1, "sub-agent failed: boom", &notice)
            .await
            .expect("store the end");

        assert_eq!(persistence.committed_writes() - before, 1);
        assert_eq!(agent.journal.waiting(AgentId::Main).notifications(), 1);
        let log_guard = log.lock().await;
        let sub_head = log_guard
            .latest_leaf(AgentId::Sub(1))
            .expect("sub-agent thread head exists");
        let convo = log_guard.all().linearize(&sub_head, AgentId::Sub(1));
        // The run's end closes its thread, with what the parent was handed.
        match &convo.entries().last().expect("at least one entry").entry {
            LogEntryKind::SubAgentEnd { conclusion, report } => {
                assert_eq!(*conclusion, SubAgentConclusion::Failed);
                assert_eq!(report, "sub-agent failed: boom");
            }
            other => panic!("expected the run's end record, got {other:?}"),
        }
        // It is not part of what the sub-agent's model reads.
        assert_eq!(convo.agent_messages().len(), 1);
        drop(log_guard);

        let before = persistence.committed_writes();
        let second = end(1, "replacement", &notice)
            .await
            .expect_err("a second end is refused")
            .to_string();
        assert!(second.contains("already has its end record"), "{second}");
        assert_eq!(
            persistence.committed_writes(),
            before,
            "neither fact changed"
        );
        assert_eq!(
            agent.journal.turn(AgentId::Sub(1)),
            crate::TurnState::Stopped
        );
        agent
            .message(AgentId::Sub(1), user_msg("and now?"))
            .await
            .expect("a later turn can still write");

        agent.start(sub_start(2, "another run")).await.unwrap();
        let before = log.lock().await.len();
        persistence.refuse_sqlite_pending_writes();
        let notice = aj_agent::interrupted_run_notice(2);
        let refused = end(2, "failed", &notice).await;
        assert!(refused.is_err());
        assert_eq!(log.lock().await.len(), before, "no end held in memory");
        assert_eq!(agent.journal.waiting(AgentId::Main).notifications(), 1);
        let id = log.lock().await.session_id().to_owned();
        let reopened = SessionLog::resume(&persistence, &id).unwrap();
        assert_eq!(
            reopened.len(),
            before,
            "the end rolled back with the notification"
        );
        assert_eq!(reopened.waiting(AgentId::Main).notifications(), 1);
    }

    #[tokio::test]
    async fn sub_agent_continuation_chains_on_existing_subthread() {
        // A re-prompt of a retained sub-agent emits no new
        // `SubAgentStart`; its `MessageEnd` events must chain onto the
        // existing sub-thread leaf, not re-anchor at the parent head.
        let (_dir, log) = fresh_log();
        {
            let mut log_guard = log.lock().await;
            log_guard
                .append(AgentId::Main, message_entry(user_msg("hi")))
                .expect("u");
            log_guard
                .append(AgentId::Main, message_entry(assistant_text("ack")))
                .expect("a");
        }

        let agent = TestAgent::new(&log);

        // Initial sub-agent run: anchored at the parent head.
        agent
            .start(sub_start(1, "do thing"))
            .await
            .expect("emit start");
        agent
            .message(AgentId::Sub(1), user_msg("do it"))
            .await
            .expect("emit user");
        agent
            .message(AgentId::Sub(1), assistant_text("done"))
            .await
            .expect("emit assistant");

        // Continuation: no `SubAgentStart`, just more messages.
        agent
            .message(AgentId::Sub(1), user_msg("more"))
            .await
            .expect("emit continuation user");
        agent
            .message(AgentId::Sub(1), assistant_text("done again"))
            .await
            .expect("emit continuation assistant");

        let log_guard = log.lock().await;
        let sub_head = log_guard
            .latest_leaf(AgentId::Sub(1))
            .expect("sub-agent thread head exists");
        let convo = log_guard.all().linearize(&sub_head, AgentId::Sub(1));
        let entries: Vec<_> = convo.entries().to_vec();

        // One spawn entry + four messages live in a single linear
        // sub-thread, in order: chaining (not re-anchoring) is what
        // keeps the continuation in the same thread after the
        // initial leaf.
        assert_eq!(entries.len(), 5, "got entries: {entries:#?}");
        let texts: Vec<String> = entries[1..].iter().map(entry_text).collect();
        assert_eq!(
            texts,
            vec![
                "do it".to_string(),
                "done".to_string(),
                "more".to_string(),
                "done again".to_string(),
            ]
        );

        // The continuation's first user message ("more") chains onto
        // the prior sub-thread leaf (assistant "done"), not the parent.
        let done = &entries[2];
        let more = &entries[3];
        assert_eq!(more.parent_id.as_ref(), Some(&done.id));
    }

    /// Extract the concatenated text of a wire message entry. Panics on
    /// non-message entries; the sub-thread tests only enqueue messages.
    fn entry_text(entry: &LogEntry) -> String {
        let message = match &entry.entry {
            LogEntryKind::Message { message } => message,
            other => panic!("expected Message entry, got {other:?}"),
        };
        match message.as_stored_wire() {
            Some(Message::User(u)) => u
                .content
                .iter()
                .filter_map(|c| match c {
                    aj_models::types::UserContent::Text(t) => Some(t.text.as_str()),
                    _ => None,
                })
                .collect(),
            Some(Message::Assistant(a)) => a
                .content
                .iter()
                .filter_map(|c| match c {
                    AssistantContent::Text(t) => Some(t.text.as_str()),
                    _ => None,
                })
                .collect(),
            other => panic!("expected user/assistant message, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn sub_agent_assistant_without_anchor_returns_error() {
        // No `SubAgentStart` seeded the sub thread beforehand: the
        // thread has no leaf, so the store call should fail.
        let (_dir, log) = fresh_log();
        let agent = TestAgent::new(&log);

        let before = log.lock().await.len();
        let err = agent
            .message(AgentId::Sub(2), assistant_text("done"))
            .await
            .expect_err("emit should fail when sub-agent thread is empty");
        assert!(matches!(
            err.downcast_ref::<crate::SessionError>(),
            Some(crate::SessionError::InvalidAppend(_))
        ));
        assert_eq!(
            log.lock().await.len(),
            before,
            "no orphan child entry was stored"
        );
    }

    /// One thing a journal's stream sent: a committed entry at its
    /// position, or an announcement.
    #[derive(Debug)]
    enum Sent {
        Entry(u64, Arc<LogEntry>),
        Event(AgentEvent),
    }

    /// Everything the journal has already sent, in order. The journal
    /// sends inline, so by the time a store call or an `emit` returns its
    /// item is in the channel.
    fn drain(rx: &mut tokio::sync::mpsc::UnboundedReceiver<Committed>) -> Vec<Sent> {
        let mut out = Vec::new();
        while let Ok(item) = rx.try_recv() {
            match item {
                Committed::Entries(entries, _) => {
                    let entries = entries.entries.into_iter();
                    out.extend(entries.map(|placed| Sent::Entry(placed.seq, placed.entry)));
                }
                Committed::Event { event, .. } | Committed::ThreadEvent { event, .. } => {
                    out.push(Sent::Event(event))
                }
            }
        }
        out
    }

    /// The entries among `sent`, each with its position.
    fn entries(sent: &[Sent]) -> Vec<(u64, &LogEntry)> {
        let entries = sent.iter().filter_map(|sent| match sent {
            Sent::Entry(seq, entry) => Some((*seq, entry.as_ref())),
            Sent::Event(_) => None,
        });
        entries.collect()
    }

    /// The entries a client that attaches to `log` now is given in its
    /// block, each with its position.
    fn attached(log: &SessionLog) -> Vec<(u64, Arc<LogEntry>)> {
        let block = log.client_read().block(None).expect("read the block");
        assert!(block.start.is_some(), "a fresh block");
        let entries = block.entries.entries.into_iter();
        entries.map(|placed| (placed.seq, placed.entry)).collect()
    }

    /// The positions of every entry the journal has already sent, one
    /// list per commit, and the name of each announcement.
    fn stream_items(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<Committed>,
    ) -> Vec<(Vec<u64>, Vec<String>)> {
        let mut out = Vec::new();
        while let Ok(item) = rx.try_recv() {
            out.push(match item {
                Committed::Entries(entries, _) => {
                    let ids = entries.entries.iter().map(|e| e.entry.id.clone());
                    let ids = ids.collect();
                    (entries.entries.iter().map(|e| e.seq).collect(), ids)
                }
                Committed::Event { .. } | Committed::ThreadEvent { .. } => (Vec::new(), Vec::new()),
            });
        }
        out
    }

    /// The id of the entry at 1-based position `seq`.
    ///
    /// By index rather than by filtering the entries: a hole in the
    /// append order would shift what a filtered position names, and a tag
    /// is exactly a position.
    async fn entry_id_at(log: &Arc<TokioMutex<SessionLog>>, seq: u64) -> Option<String> {
        let index = usize::try_from(seq).expect("fits usize") - 1;
        log.lock()
            .await
            .all()
            .entries_in_order()
            .get(index)
            .map(|entry| entry.id.clone())
    }

    #[tokio::test]
    async fn the_settings_before_a_prompt_are_the_same_watched_and_attached() {
        use aj_agent::message::{TaskNotification, TaskNotificationKind, TaskOutcome};

        for seeded in [false, true] {
            let (_dir, log) = fresh_log();
            let agent = TestAgent::new(&log);
            let mut rx = agent.journal.stream();
            let mut initial = SessionSettings::default();
            if seeded {
                let mut guard = log.lock().await;
                guard
                    .append(
                        AgentId::Main,
                        LogEntryKind::ModelChange {
                            provider: "provider".into(),
                            model_id: "seed".into(),
                            context_window: 0,
                        },
                    )
                    .unwrap();
                guard
                    .append(
                        AgentId::Main,
                        LogEntryKind::AccountChange {
                            provider: "provider".into(),
                            account: Some("work".into()),
                        },
                    )
                    .unwrap();
                guard
                    .append(
                        AgentId::Main,
                        LogEntryKind::AccountChange {
                            provider: "other".into(),
                            account: Some("".into()),
                        },
                    )
                    .unwrap();
                guard
                    .append(
                        AgentId::Main,
                        LogEntryKind::ThinkingChange {
                            level: "high".into(),
                        },
                    )
                    .unwrap();
                initial.model = Some(("provider".into(), "seed".into()));
                initial.accounts = [
                    ("provider".into(), "work".into()),
                    ("other".into(), "".into()),
                ]
                .into();
                initial.thinking = Some("high".into());
            }
            let first = user_msg("first");
            agent.message(AgentId::Main, first.clone()).await.unwrap();
            agent
                .message(
                    AgentId::Main,
                    AgentMessage::wire(Message::Assistant(AssistantMessage {
                        provider: "provider".into(),
                        model: "actually-used".into(),
                        account: Some("not-a-session-pin".into()),
                        ..AssistantMessage::empty()
                    })),
                )
                .await
                .unwrap();
            {
                let mut guard = log.lock().await;
                guard
                    .append(
                        AgentId::Main,
                        LogEntryKind::AccountChange {
                            provider: "provider".into(),
                            account: None,
                        },
                    )
                    .unwrap();
                guard
                    .append(
                        AgentId::Main,
                        LogEntryKind::ThinkingChange {
                            level: "off".into(),
                        },
                    )
                    .unwrap();
                guard
                    .append(
                        AgentId::Main,
                        LogEntryKind::SpeedChange {
                            speed: "standard".into(),
                        },
                    )
                    .unwrap();
                guard
                    .append(
                        AgentId::Main,
                        LogEntryKind::VerbosityChange {
                            verbosity: "default".into(),
                        },
                    )
                    .unwrap();
                guard
                    .append(
                        AgentId::Main,
                        LogEntryKind::EnvChange {
                            env: [("TOKEN".into(), "secret-env-value".into())].into(),
                        },
                    )
                    .unwrap();
            }
            agent.start(sub_start(1, "child")).await.unwrap();
            for (agent_id, message) in [
                (AgentId::Sub(1), user_msg("child prompt")),
                (AgentId::Sub(1), assistant_text("child answer")),
                (
                    AgentId::Main,
                    AgentMessage::task_notification(TaskNotification::new(
                        "job".into(),
                        TaskNotificationKind::Bash,
                        TaskOutcome::Succeeded,
                        "done".into(),
                    )),
                ),
                (AgentId::Main, tool_result("call", "read_file", "body")),
            ] {
                agent.message(agent_id, message).await.unwrap();
            }
            let second = user_msg("second");
            agent
                .bus
                .emit(AgentEvent::MessageStart {
                    agent_id: AgentId::Main,
                })
                .await;
            agent.message(AgentId::Main, second.clone()).await.unwrap();
            let mut expected_second = initial.clone();
            expected_second.model = Some(("provider".into(), "actually-used".into()));
            expected_second.accounts.remove("provider");
            expected_second.thinking = Some("off".into());
            expected_second.speed = Some("standard".into());
            expected_second.verbosity = Some("default".into());

            // Consume only after later settings exist. Delivery-time state must
            // not replace either message's historical parent-path baseline.
            let mut guard = log.lock().await;
            guard
                .append(
                    AgentId::Main,
                    LogEntryKind::ModelChange {
                        provider: "later".into(),
                        model_id: "later".into(),
                        context_window: 0,
                    },
                )
                .unwrap();
            guard
                .append(
                    AgentId::Main,
                    LogEntryKind::ThinkingChange {
                        level: "max".into(),
                    },
                )
                .unwrap();
            let resumed = SessionLog::resume(
                &ProjectSessions::new(guard.path().parent().unwrap().to_path_buf()),
                guard.session_id(),
            )
            .unwrap();
            drop(guard);
            // The entries appended beside the journal are published with
            // its next write.
            agent.journal.record(|_| Ok(())).await.unwrap();
            // A client that watched was sent the entries one that attaches
            // now is given, at the same positions. Its rows show what the
            // entries before each prompt recorded, so both show the same.
            let sent = drain(&mut rx);
            let watched: Vec<_> = entries(&sent)
                .into_iter()
                .map(|(seq, entry)| (seq, entry.id.clone()))
                .collect();
            let given = attached(&resumed);
            let given: Vec<_> = given
                .iter()
                .map(|(seq, entry)| (*seq, entry.id.clone()))
                .collect();
            assert_eq!(watched, given);
            // What was recorded before each prompt is what was set then,
            // not what is set when the prompt is read.
            let all = resumed.all();
            let before = |message: &AgentMessage| {
                let parent = all.parent_of(&message.id().to_string()).unwrap();
                all.linearize(parent, AgentId::Main).settings()
            };
            assert_eq!(before(&first), initial);
            assert_eq!(before(&second), expected_second);
        }
    }

    #[tokio::test]
    async fn the_stream_carries_each_commit_once_in_order_and_what_is_announced_beside_it() {
        let (_dir, log) = fresh_log();
        let agent = TestAgent::new(&log);
        let mut rx = agent.journal.stream();
        let (items, mut rx) = {
            // Everything goes to two readers: one counts what is sent, the
            // other is a client.
            let (tee, client) = tokio::sync::mpsc::unbounded_channel();
            let (count, counted) = tokio::sync::mpsc::unbounded_channel();
            tokio::spawn(async move {
                while let Some(item) = rx.recv().await {
                    let _ = count.send(Committed::clone(&item));
                    let _ = tee.send(item);
                }
            });
            (counted, client)
        };
        let mut items = items;

        let user = user_msg("hi");
        agent
            .message(AgentId::Main, user.clone())
            .await
            .expect("emit user message");
        agent
            .bus
            .emit(AgentEvent::Notice {
                agent_id: AgentId::Main,
                text: "nothing durable here".into(),
            })
            .await;
        agent
            .start(sub_start(1, "do thing"))
            .await
            .expect("emit sub start");
        let sub_reply = assistant_text("done");
        agent
            .message(AgentId::Sub(1), sub_reply.clone())
            .await
            .expect("emit sub message");

        // A compaction run records its checkpoint and announces nothing.
        let first_kept = log
            .lock()
            .await
            .latest_leaf(AgentId::Main)
            .expect("user leaf");
        agent
            .journal
            .record(|log| {
                log.append_compaction(
                    AgentId::Main,
                    "summary".into(),
                    first_kept.clone(),
                    Vec::new(),
                    100,
                    None,
                    None,
                    aj_models::types::Usage::default(),
                )
            })
            .await
            .expect("record the compaction checkpoint");
        // Let the tee pass everything on.
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }

        // The session is created by its first commit, so the system
        // prompt is published with the first message. Every commit is one
        // item, and of the announcements only the notice is another.
        let sent: Vec<Vec<u64>> = stream_items(&mut items)
            .into_iter()
            .map(|(seqs, _)| seqs)
            .collect();
        assert_eq!(
            sent,
            vec![vec![1, 2], vec![], vec![3], vec![4], vec![5]],
            "each entry is published once, in commit order"
        );

        let sent = drain(&mut rx);
        let committed = entries(&sent);
        let kinds: Vec<(&'static str, u64)> = committed
            .iter()
            .map(|(seq, entry)| {
                let kind = match &entry.entry {
                    LogEntryKind::SystemPrompt { .. } => "system_prompt",
                    LogEntryKind::Message { .. } => "message",
                    LogEntryKind::SubAgentSpawn { .. } => "sub_agent_spawn",
                    LogEntryKind::Compaction { .. } => "compaction",
                    other => panic!("unexpected entry {other:?}"),
                };
                (kind, *seq)
            })
            .collect();
        assert_eq!(
            kinds,
            vec![
                ("system_prompt", 1),
                ("message", 2),
                ("sub_agent_spawn", 3),
                ("message", 4),
                ("compaction", 5),
            ],
            "a client is sent each entry once, at its position, in order"
        );
        let notices = sent
            .iter()
            .filter(|sent| matches!(sent, Sent::Event(AgentEvent::Notice { .. })));
        assert_eq!(notices.count(), 1, "the announcement reaches the client");

        for (seq, entry) in &committed {
            assert_eq!(
                Some(entry.id.clone()),
                entry_id_at(&log, *seq).await,
                "an entry is sent at its own position"
            );
        }
        // A message's entry has the message's own id: that is what a
        // client keys transcript rows and branch targets on.
        assert_eq!(committed[1].1.id, user.id());
        assert_eq!(committed[3].1.id, sub_reply.id());
        let spawn_id = committed[2].1.id.clone();
        let log_guard = log.lock().await;
        let spawn_entry = log_guard
            .all()
            .entries_in_order()
            .into_iter()
            .find(|entry| entry.id == spawn_id)
            .cloned()
            .expect("spawn root in the log");
        assert!(matches!(
            spawn_entry.entry,
            LogEntryKind::SubAgentSpawn { .. }
        ));
        let before = log_guard
            .all()
            .linearize(log_guard.head().unwrap(), AgentId::Main);
        assert!(
            crate::compaction::prepare_compaction(&before, 1, TaskNotification::as_stored)
                .is_none()
        );
        assert_eq!(log_guard.stats().unwrap().compactions, 1);
        let messages = serde_json::to_value(before.messages(TaskNotification::as_stored)).unwrap();
        let occupancy =
            crate::compaction::estimate_branch_context(&before, TaskNotification::as_stored).tokens;
        drop(log_guard);

        agent
            .journal
            .compaction_failed(
                AgentId::Main,
                aj_agent::events::CompactionReason::Threshold,
                100,
                "failed after checkpoint",
            )
            .await
            .unwrap();
        let guard = log.lock().await;
        let resumed = SessionLog::resume(
            &ProjectSessions::new(guard.path().parent().unwrap().to_path_buf()),
            guard.session_id(),
        )
        .unwrap();
        let after = resumed
            .all()
            .linearize(resumed.head().unwrap(), AgentId::Main);
        assert_eq!(
            serde_json::to_value(after.messages(TaskNotification::as_stored)).unwrap(),
            messages
        );
        assert_eq!(
            crate::compaction::estimate_branch_context(&after, TaskNotification::as_stored).tokens,
            occupancy
        );
        assert_eq!(resumed.stats().unwrap().compactions, 1);
        assert!(
            crate::compaction::prepare_compaction(&after, 1, TaskNotification::as_stored).is_none(),
            "a transcript error must not make a checkpoint eligible for recompaction"
        );
    }

    #[tokio::test]
    async fn compaction_failure_survives_reopen_without_changing_context_or_accounting() {
        use aj_agent::events::CompactionReason;

        for agent_id in [AgentId::Main, AgentId::Sub(1)] {
            let (_dir, log) = fresh_log();
            let agent = TestAgent::new(&log);
            let mut rx = agent.journal.stream();
            agent.message(AgentId::Main, user_msg("hi")).await.unwrap();
            if agent_id != AgentId::Main {
                agent.start(sub_start(1, "do thing")).await.unwrap();
            }
            agent
                .message(agent_id, assistant_text("answer"))
                .await
                .unwrap();
            let filter = match agent_id {
                AgentId::Main => AgentId::Main,
                AgentId::Sub(n) => AgentId::Sub(n),
            };
            let guard = log.lock().await;
            let before = guard
                .all()
                .linearize(&guard.latest_leaf(filter).unwrap(), filter);
            assert_eq!(
                before.message_count(),
                if agent_id == AgentId::Main { 2 } else { 1 }
            );
            let messages = serde_json::to_value(before.agent_messages()).unwrap();
            let occupancy =
                crate::compaction::estimate_branch_context(&before, TaskNotification::as_stored)
                    .tokens;
            let stats = guard.stats().unwrap();
            let persistence = ProjectSessions::new(guard.path().parent().unwrap().to_path_buf());
            let session_id = guard.session_id().to_string();
            let count = guard.len();
            drop(guard);
            drain(&mut rx);

            let is_the_failure = |entry: &LogEntry| {
                matches!(
                    &entry.entry,
                    LogEntryKind::CompactionFailed { reason: CompactionReason::Overflow, tokens_before: 1234, error }
                        if error == "summarizer unavailable"
                ) && entry.agent() == Some(agent_id)
            };
            agent
                .journal
                .compaction_failed(
                    agent_id,
                    CompactionReason::Overflow,
                    1234,
                    "summarizer unavailable",
                )
                .await
                .unwrap();
            let sent = drain(&mut rx);
            let [Sent::Entry(seq, failure)] = &sent[..] else {
                panic!("the failure is one entry: {sent:?}");
            };
            assert!(is_the_failure(failure), "{failure:?}");
            assert_eq!(*seq, u64::try_from(count).unwrap() + 1);
            let identity = (*seq, failure.id.clone());

            agent.bus.emit(AgentEvent::CompactionEnd { agent_id }).await;
            let canceled = drain(&mut rx);
            assert!(
                matches!(
                    &canceled[..],
                    [Sent::Event(AgentEvent::CompactionEnd { .. })]
                ),
                "a cancellation is announced and stores nothing: {canceled:?}"
            );
            assert_eq!(log.lock().await.len(), count + 1);
            drop(agent);
            drop(log);

            // Reopen: the failure entry was committed as it was appended.
            let resumed = SessionLog::resume(&persistence, &session_id).unwrap();
            assert_eq!(resumed.len(), count + 1);
            let after = resumed
                .all()
                .linearize(&resumed.latest_leaf(filter).unwrap(), filter);
            assert_eq!(
                serde_json::to_value(after.agent_messages()).unwrap(),
                messages
            );
            assert_eq!(
                crate::compaction::estimate_branch_context(&after, TaskNotification::as_stored)
                    .tokens,
                occupancy
            );
            assert_eq!(
                serde_json::to_value(resumed.stats().unwrap().usage).unwrap(),
                serde_json::to_value(stats.usage).unwrap()
            );
            assert_eq!(
                serde_json::to_value(resumed.stats().unwrap().compaction_usage).unwrap(),
                serde_json::to_value(stats.compaction_usage).unwrap()
            );
            assert_eq!(resumed.stats().unwrap().compactions, stats.compactions);
            let given = attached(&resumed);
            let failures: Vec<_> = given
                .iter()
                .filter(|(_, entry)| is_the_failure(entry))
                .map(|(seq, entry)| (*seq, entry.id.clone()))
                .collect();
            assert_eq!(failures, vec![identity], "the failure is stored once");
        }
    }

    /// Every entry a write commits reaches the stream, also one that shows
    /// nothing, in order with what is announced around it. A write that
    /// commits nothing sends nothing.
    #[tokio::test]
    async fn record_publishes_every_entry_it_commits() {
        let (_dir, log) = fresh_log();
        let journal = Journal::new(Arc::clone(&log));
        let mut rx = journal.stream();
        let store = |text| {
            let message = user_msg(text);
            let journal = journal.clone();
            async move { journal.message(AgentId::Main, &message).await }
        };
        store("first").await.expect("commit");

        let entry = journal
            .record(|log| {
                log.append(
                    AgentId::Main,
                    LogEntryKind::ThinkingChange {
                        level: "high".into(),
                    },
                )
            })
            .await
            .expect("record");
        let confirmation = AgentEvent::Notice {
            agent_id: AgentId::Main,
            text: "confirmed".into(),
        };
        journal.announce(confirmation);
        journal
            .record(|_| Ok(()))
            .await
            .expect("a write that appends nothing");
        store("second").await.expect("commit");

        let mut seen = Vec::new();
        while let Ok(item) = rx.try_recv() {
            seen.push(match item {
                Committed::Entries(entries, _) => {
                    ("entries", entries.entries.iter().map(|e| e.seq).collect())
                }
                Committed::Event { .. } | Committed::ThreadEvent { .. } => ("event", Vec::new()),
            });
        }
        assert_eq!(entry.seq, 3);
        assert_eq!(
            seen,
            vec![
                ("entries", vec![1, 2]),
                ("entries", vec![3]),
                ("event", vec![]),
                ("entries", vec![4]),
            ]
        );

        journal.close();
        let refused = journal.record(|log| {
            log.append(
                AgentId::Main,
                LogEntryKind::ThinkingChange {
                    level: "off".into(),
                },
            )
        });
        assert!(matches!(
            refused.await,
            Err(crate::log::SessionError::Closed)
        ));
        assert_eq!(
            log.lock().await.last_seq(),
            4,
            "a refused write appends nothing"
        );
        // So is what is written beside the entries.
        let ended = journal.set_turn(AgentId::Main, crate::TurnState::Idle);
        assert!(ended.is_err(), "a turn's end was stored");
        assert_eq!(journal.turn(AgentId::Main), crate::TurnState::Working);
        assert!(journal.allocate_task().is_err(), "a task id was stored");
        assert_eq!(log.lock().await.last_task_id().expect("read"), 0);
    }

    /// A batch announces the last successful commit's stored timestamp, even
    /// when a later write fails. Empty publications carry nothing forward.
    #[tokio::test]
    async fn publication_carries_the_last_successful_commit_timestamp() {
        for fail in [false, true] {
            let (_dir, log) = fresh_log();
            let journal = Journal::new(Arc::clone(&log));
            let mut stream = journal.stream();
            let result = journal
                .record(|log| {
                    for text in ["first", "second"] {
                        log.append(AgentId::Main, message_entry(user_msg(text)))?;
                    }
                    if fail {
                        crate::log::test_support::fail_sqlite_commits(&mut *log.log);
                        log.append(AgentId::Main, message_entry(user_msg("refused")))?;
                    }
                    Ok(())
                })
                .await;
            assert_eq!(result.is_err(), fail);
            let Committed::Entries(entries, at) = stream.try_recv().expect("committed batch")
            else {
                panic!("expected entries");
            };
            assert_eq!(entries.last_seq(), Some(3));
            assert_eq!(
                at,
                log.lock()
                    .await
                    .storage_metadata()
                    .unwrap()
                    .unwrap()
                    .modified_at
            );
            let empty = journal.record(|_| Ok(())).await;
            assert_eq!(empty.is_err(), fail, "a failed commit ends the writer");
            assert!(stream.try_recv().is_err(), "nothing else was committed");
        }
    }

    /// A tool batch commits one entry per result, and each is published
    /// with its own position.
    #[tokio::test]
    async fn each_result_of_a_tool_batch_is_published_with_its_own_entry() {
        let (_dir, log) = fresh_log();
        let agent = TestAgent::new(&log);
        let mut rx = agent.journal.stream();

        agent
            .message(AgentId::Main, user_msg("read three files"))
            .await
            .expect("emit the prompt");
        let batch = AgentMessage::wire(Message::Assistant(AssistantMessage {
            content: (1..=3)
                .map(|n| {
                    AssistantContent::ToolCall(aj_models::types::ToolCall {
                        is_raw: false,
                        id: format!("tu-{n}"),
                        name: "read_file".into(),
                        arguments: serde_json::json!({"path": format!("/tmp/{n}")}),
                    })
                })
                .collect(),
            ..AssistantMessage::empty()
        }));
        agent
            .message(AgentId::Main, batch)
            .await
            .expect("emit the batch");
        let results: Vec<AgentMessage> = (1..=3)
            .map(|n| tool_result(&format!("tu-{n}"), "read_file", &format!("body {n}")))
            .collect();
        for result in &results {
            agent
                .message(AgentId::Main, result.clone())
                .await
                .expect("emit a tool result");
        }

        let sent = stream_items(&mut rx);
        // Entry 1 is the system prompt: the prompt, the batch and its
        // three results follow.
        let seqs: Vec<Vec<u64>> = sent.iter().map(|(seqs, _)| seqs.clone()).collect();
        assert_eq!(seqs, vec![vec![1, 2], vec![3], vec![4], vec![5], vec![6]]);
        for (seqs, ids) in &sent {
            for (seq, id) in seqs.iter().zip(ids) {
                assert_eq!(
                    Some(id.clone()),
                    entry_id_at(&log, *seq).await,
                    "an entry is published at its own position"
                );
            }
        }
        let tagged_results: Vec<&str> = sent[2..].iter().map(|(_, ids)| ids[0].as_str()).collect();
        let expected: Vec<&str> = results.iter().map(|message| message.id()).collect();
        assert_eq!(
            tagged_results, expected,
            "each result is published under its own message id"
        );

        // The main thread reads back as the messages that were stored.
        let guard = log.lock().await;
        let head = guard.latest_leaf(AgentId::Main).expect("a main head");
        let convo = guard.all().linearize(&head, AgentId::Main);
        let stored = convo.messages(TaskNotification::as_stored);
        let [
            Message::User(_),
            Message::Assistant(_),
            Message::ToolResult(first),
            Message::ToolResult(second),
            Message::ToolResult(third),
        ] = stored.as_slice()
        else {
            panic!("the prompt, the batch and its three results: {stored:?}");
        };
        for (n, result) in [first, second, third].into_iter().enumerate() {
            assert_eq!(result.tool_call_id, format!("tu-{}", n + 1));
            assert!(!result.is_error);
        }
    }

    #[tokio::test]
    async fn a_dropped_receiver_fails_no_write_and_no_announcement() {
        let (_dir, log) = fresh_log();
        let agent = TestAgent::new(&log);
        let rx = agent.journal.stream();
        drop(rx);

        // A failed store call ends the turn, so an absent consumer must
        // not surface as one.
        agent
            .message(AgentId::Main, user_msg("hi"))
            .await
            .expect("emit must not fail on a closed sink");
        assert_eq!(
            log.lock().await.len(),
            2,
            "the message is still persisted with no consumer attached"
        );
    }

    /// What waits for an agent has one owner. An accepted input is saved
    /// before it waits, a drain gets each item as the message it became,
    /// already stored and published, in arrival order per kind, and a
    /// commit the store refuses leaves the item waiting. A journal opened
    /// later finds what still waits without being handed anything.
    #[tokio::test]
    async fn a_waiting_item_becomes_its_message_in_the_commit_that_takes_it() {
        use aj_agent::message::{TaskNotification, TaskNotificationKind, TaskOutcome};
        use aj_agent::queue::{PendingKind, QueueEdit, WaitingKind};
        use aj_models::types::UserContent;

        let dir = TempDir::new().expect("temp dir");
        let persistence = ProjectSessions::new(dir.path().join("sessions"));
        let mut log = SessionLog::create(&persistence).expect("create log");
        log.set_system_prompt("prompt".into()).expect("prompt");
        let id = log.session_id().to_owned();
        let journal = Journal::new(Arc::new(TokioMutex::new(log)));
        let mut stream = journal.stream();
        let main = AgentId::Main;
        let follow_ups = WaitingKind::Input(PendingKind::FollowUp);
        let steering = WaitingKind::Input(PendingKind::Steering);
        let notice = |body: &str| {
            AgentMessage::task_notification(TaskNotification::new(
                "make".into(),
                TaskNotificationKind::Bash,
                TaskOutcome::Succeeded,
                body.into(),
            ))
        };

        // The first prompt is stored as a message, so the agent has a
        // thread for what waits.
        journal.message(main, &user_msg("first")).await.unwrap();
        let text = [UserContent::text("queued")];
        let queue = QueueEdit::FollowUp(&text);

        // A save the store refuses is not acknowledged and nothing waits.
        persistence.refuse_sqlite_pending_writes();
        assert!(journal.edit_input(main, queue).await.is_err());
        assert!(journal.waiting(main).is_empty());
        persistence.allow_sqlite_pending_writes();

        journal.edit_input(main, queue).await.unwrap();
        let (one, two) = (notice("one"), notice("two"));
        journal.finish_task(1, main, &one).unwrap();
        journal.finish_task(2, main, &two).unwrap();
        let (_, queued) = journal.waiting(main).input().expect("it waits");
        assert_eq!(journal.all_waiting().len(), 1, "one agent has work");
        while stream.try_recv().is_ok() {}

        // Nothing of another kind is taken.
        assert!(
            journal
                .take_waiting(main, steering)
                .await
                .unwrap()
                .is_none()
        );

        // A refused commit takes nothing and publishes nothing.
        persistence.refuse_sqlite_pending_writes();
        let notifications = WaitingKind::TaskNotification;
        assert!(journal.take_waiting(main, notifications).await.is_err());
        assert!(journal.take_waiting(main, follow_ups).await.is_err());
        persistence.allow_sqlite_pending_writes();
        assert!(stream.try_recv().is_err(), "a refused take was published");
        assert_eq!(journal.waiting(main).notifications(), 2);
        assert_eq!(journal.waiting(main).input().unwrap().1, queued);

        // A failed append ends this writer. The next one finds everything
        // by opening the session.
        journal.close();
        drop((journal, stream));
        let log = SessionLog::resume(&persistence, &id).expect("resume");
        assert_eq!(log.len(), 2, "a refused take stored a message");
        let journal = Journal::new(Arc::new(TokioMutex::new(log)));
        let mut stream = journal.stream();
        assert_eq!(journal.waiting(main).notifications(), 2);

        // Each take is one commit: the message, under the item's id.
        let mut taken = Vec::new();
        for kind in [notifications, notifications, notifications, follow_ups] {
            let before = persistence.committed_writes();
            let Some(message) = journal.take_waiting(main, kind).await.unwrap() else {
                assert_eq!(persistence.committed_writes(), before);
                continue;
            };
            assert_eq!(persistence.committed_writes(), before + 1);
            let Some(Committed::Entries(published, _)) = stream.try_recv().ok() else {
                panic!("a take publishes the message it stored");
            };
            let entry = &published.entries.last().expect("its entry").entry;
            assert_eq!(entry.id, message.id());
            taken.push(message.id().to_owned());
        }
        assert_eq!(taken, [one.id(), two.id(), queued.id.as_str()]);
        assert!(journal.waiting(main).is_empty());

        // What is accepted now waits for whoever opens the session next.
        journal.edit_input(main, queue).await.unwrap();
        let (_, left) = journal.waiting(main).input().expect("it waits");
        journal.close();
        drop((journal, stream));
        let log = SessionLog::resume(&persistence, &id).expect("resume");
        let stored: Vec<String> = log
            .all()
            .entries_in_order()
            .iter()
            .map(|e| e.id.clone())
            .collect();
        assert_eq!(stored[2..], taken, "each item is one stored message");
        let journal = Journal::new(Arc::new(TokioMutex::new(log)));
        assert_eq!(
            journal.waiting(main).input().map(|(_, input)| input),
            Some(left)
        );
        let delivered = journal.take_waiting(main, follow_ups).await.unwrap();
        assert!(delivered.is_some() && journal.waiting(main).is_empty());
    }
}
