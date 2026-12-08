//! The one object a hosted session is written through: its entries, the
//! input that waits for its agents, its task records, the state of its
//! turns and its label.
//!
//! A write of the log goes through [`JournalGuard::record`], under the log
//! lock: it appends, then sends the entries it committed to the journal's
//! [`Journal::stream`], still under that lock. The stream's order is
//! therefore the order of commits, and whoever reads the stream learns of
//! every entry from it, with its position and thread.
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
//! A session hands its [`Journal`] to its agents as their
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
//! ([`Journal::edit_input`]) or by the first write of work. That write
//! publishes them with its own.
//!
//! # A busy database
//!
//! This module holds the one policy for a hosted session's write that
//! finds the database locked by another connection. Such a write has
//! changed nothing. A journal sets its session's write connection, once,
//! to wait [`BUSY_WAIT`] for the lock, so no single try holds a thread or
//! the connection for longer. The write is then made again, with pauses
//! in between, until it lands or [`BUSY_PATIENCE`] has passed since its
//! first try. Then it fails with the busy error. That refuses the one
//! action it was for, a turn for example, and the log stays writable.
//!
//! [`JournalGuard::record`] does this for every write under the log
//! lock: an entry, an input, a label, a head switch. [`Journal::set_turn`]
//! does it for a turn's end. Both pause without holding a thread. A task
//! record is written by a caller that cannot await, so its pauses sleep
//! on the calling thread. A task's end is tried once: its driver makes
//! the write again itself.

use std::collections::BTreeMap;
use std::ops::Deref;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use aj_agent::bus::{EventSubscriptions, SubscriptionHandle, listener_from_sync};
use aj_agent::events::{AgentEvent, AgentId, CompactionReason, SubAgentConclusion};
use aj_agent::message::AgentMessage;
use aj_agent::queue::{QueueEdit, WaitingKind, WaitingList};
use aj_agent::store::{SessionStore, StoreFuture, SubAgentStart, TurnEnd};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::sync::{Mutex as TokioMutex, MutexGuard as TokioMutexGuard};

use crate::log::{AgentLog, Entries, EntryRef, LogEntryKind, SessionError, SessionLog};
use crate::tasks::TaskRecord;
use crate::turn::TurnState;

/// How long one try of a write waits for another connection's lock on the
/// session database. The wait blocks the thread that runs the write, so it
/// is short, and the pauses between tries do the waiting.
pub const BUSY_WAIT: Duration = Duration::from_millis(50);

/// The pause before a busy write is tried again. It doubles from the first
/// value up to the second.
const BUSY_PAUSE: (Duration, Duration) = (Duration::from_millis(25), Duration::from_millis(200));

/// How long a busy write is tried for, counted from its first try. A
/// writer that holds the database longer than this, a bulk import of a
/// very large session for example, fails the write.
pub const BUSY_PATIENCE: Duration = Duration::from_secs(5);

/// The pause before the next try of a busy write whose first try was
/// `elapsed` ago, or `None` when the pause would end after
/// [`BUSY_PATIENCE`]. `pause` is the pause to make, and is lengthened for
/// the try after.
fn next_pause(elapsed: Duration, pause: &mut Duration) -> Option<Duration> {
    let now = *pause;
    (elapsed + now <= BUSY_PATIENCE).then(|| {
        *pause = (now * 2).min(BUSY_PAUSE.1);
        now
    })
}

/// Make `write`, a write of a hosted session, again for as long as it
/// fails because the database is busy (see the [module docs](self)). The
/// pauses hold no thread. `write` must have changed nothing when it fails
/// as busy, which every write on a session's connection guarantees.
async fn retry_busy<T>(
    mut write: impl FnMut() -> Result<T, SessionError>,
) -> Result<T, SessionError> {
    let started = tokio::time::Instant::now();
    let mut pause = BUSY_PAUSE.0;
    loop {
        match write() {
            Err(error) if error.is_busy() => match next_pause(started.elapsed(), &mut pause) {
                Some(wait) => tokio::time::sleep(wait).await,
                None => return Err(error),
            },
            result => return result,
        }
    }
}

/// [`retry_busy`] for a caller that cannot await: the pauses sleep on the
/// calling thread, so it is held for up to [`BUSY_PATIENCE`]. The
/// connection is not held across a pause.
fn retry_busy_blocking<T>(
    mut write: impl FnMut() -> Result<T, SessionError>,
) -> Result<T, SessionError> {
    let started = std::time::Instant::now();
    let mut pause = BUSY_PAUSE.0;
    loop {
        match write() {
            Err(error) if error.is_busy() => match next_pause(started.elapsed(), &mut pause) {
                Some(wait) => std::thread::sleep(wait),
                None => return Err(error),
            },
            result => return result,
        }
    }
}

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
}

/// Writes a session's log and streams what each write publishes.
///
/// Clones share one journal.
#[derive(Clone)]
pub struct Journal(Arc<JournalInner>);

struct JournalInner {
    log: Arc<TokioMutex<SessionLog>>,
    /// Where every write's items go once it is committed. Unbounded: the
    /// send happens under the log guard, where a blocking send would stall
    /// every append of the session. Flow control belongs downstream.
    stream: StdMutex<Option<UnboundedSender<Committed>>>,
    /// The log's write connection, for the writes that do not wait for
    /// the log lock (see the [module docs](self)). It also holds the mark
    /// [`Journal::close`] sets.
    writer: crate::log::SharedStore,
    /// What waits for the session's agents, read without waiting for a
    /// write on that connection.
    held: crate::log::SharedHeld,
    /// Keeps the listener of [`Journal::forward`] subscribed.
    forwarding: StdMutex<Option<SubscriptionHandle>>,
}

/// The log lock of a journal's session, taken through the journal.
///
/// Reads go through `Deref`. Appends go through [`Self::record`], which is
/// what publishes them.
pub struct JournalGuard<'a> {
    journal: &'a Journal,
    log: TokioMutexGuard<'a, SessionLog>,
}

impl Journal {
    /// The journal of `log`, which nothing holds locked yet. From here on
    /// a write of the session waits [`BUSY_WAIT`] for a busy database and
    /// is made again (see the [module docs](self)).
    pub fn new(log: Arc<TokioMutex<SessionLog>>) -> Self {
        let (writer, held) = {
            let mut log = log
                .try_lock()
                .expect("a journal is made for a log nothing holds yet");
            // What was committed before there was a journal has no reader
            // of its stream.
            log.take_committed();
            if let Err(error) = log.set_busy_wait(BUSY_WAIT) {
                // Each try then waits as long as an open does.
                tracing::warn!("could not set the session database's busy wait: {error}");
            }
            (log.share_writer(), log.share_held())
        };
        Self(Arc::new(JournalInner {
            log,
            stream: StdMutex::new(None),
            writer,
            held,
            forwarding: StdMutex::new(None),
        }))
    }

    /// This journal as the store of a session's agents.
    pub fn store(&self) -> Arc<dyn SessionStore> {
        Arc::new(self.clone())
    }

    /// Send what the agents of `bus` announce to the stream, in the order
    /// they announce it, for as long as the bus lives. A later call
    /// replaces an earlier one. A bus carries what is in flight only, so
    /// nothing an agent stored comes this way.
    pub fn forward(&self, bus: &EventSubscriptions) {
        let journal = self.clone();
        let handle = bus.subscribe(listener_from_sync(move |event| {
            journal.announce(event.clone());
        }));
        *self.0.forwarding.lock().expect("journal mutex poisoned") = Some(handle);
    }

    /// Announce `event` on the stream. Nothing is stored for it.
    pub fn announce(&self, event: AgentEvent) {
        self.send(Committed::Event { event });
    }

    /// Store that a compaction of `agent`'s thread failed, as a record the
    /// transcript shows and the model never reads.
    pub async fn compaction_failed(
        &self,
        agent: AgentId,
        reason: CompactionReason,
        tokens_before: u64,
        error: &str,
    ) -> Result<EntryRef, SessionError> {
        self.record(|log| {
            let failed = LogEntryKind::CompactionFailed {
                reason,
                tokens_before,
                error: error.to_owned(),
            };
            log.append(agent, failed)
        })
        .await
    }

    /// Send what every write from now on publishes to the returned stream.
    /// The entries the receiver gets are already stored. Writes arrive in
    /// commit order, so the entries each one appended have higher positions
    /// than those of the write before.
    ///
    /// A dropped receiver is ignored, so an absent consumer never fails a
    /// write.
    pub fn stream(&self) -> UnboundedReceiver<Committed> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        *self.0.stream.lock().expect("journal stream mutex poisoned") = Some(tx);
        rx
    }

    /// Close the session for writing. Every later write is refused,
    /// whatever it writes: an entry, pending work, a task record, a turn
    /// state, a label. Returns with no write to the store in progress, so
    /// the store then holds exactly what it will hold when the session is
    /// next opened. It does not wait for the log lock: a write that waits
    /// for the log has written nothing.
    ///
    /// This is how a host lets go of a session. Whatever still runs for
    /// the session is stopped afterwards and can write nothing, so the
    /// host leaves what a host that died at this moment leaves. It also
    /// keeps a task that outlives the session from writing after another
    /// host has taken the session.
    ///
    /// A refused write is an error to its caller, which was therefore
    /// told nothing was saved.
    pub fn close(&self) {
        // Every write holds this lock, so none is mid-write now.
        self.writer().close();
    }

    pub fn is_closed(&self) -> bool {
        self.writer().is_closed()
    }

    /// The session's write connection, locked for one write.
    fn writer(&self) -> std::sync::MutexGuard<'_, crate::log::StoreHandle> {
        self.0.writer.lock().expect("SQLite mutex poisoned")
    }

    /// What the host holds of its threads, locked for a memory access.
    fn held(&self) -> std::sync::MutexGuard<'_, crate::log::Held> {
        self.0.held.lock().expect("held state mutex poisoned")
    }

    /// The state of `agent`'s turn. A sub-agent's is that of its run on
    /// the selected branch as this process stored or picked it up, and
    /// idle before either. Reads no database, takes no log lock and waits
    /// for no write.
    pub fn turn(&self, agent: AgentId) -> TurnState {
        self.held().turn_of(agent)
    }

    /// The sub-agents of the selected branch whose turn this process
    /// started and has not ended, in ascending order. Reads no database,
    /// takes no log lock and waits for no write.
    pub fn working_subs(&self) -> Vec<usize> {
        self.held().working_subs()
    }

    /// The agents of the selected branch whose turn reads as interrupted
    /// and waits for the user's `continue`: the main agent first, then
    /// sub-agents by number. A sub-agent is among them once its turn was
    /// read, which an open does for each one its last host left work for.
    /// Reads no database, takes no log lock and waits for no write.
    pub fn interrupted(&self) -> Vec<AgentId> {
        self.held().interrupted()
    }

    /// Store `turn` for `agent`. An append stores the state its entry
    /// leaves, so this is for a turn that ends without an entry that says
    /// so. A refused save leaves the state as it was, and the caller does
    /// not go on. A busy database is waited out (see the
    /// [module docs](self)). Takes no log lock.
    pub async fn set_turn(&self, agent: AgentId, turn: TurnState) -> Result<(), SessionError> {
        retry_busy(|| self.writer().set_turn(agent, turn)).await
    }

    /// Allocate a task id that no later process can reuse. A draft cannot
    /// allocate one.
    ///
    /// This and the two writes after it are for a caller that cannot
    /// await: a busy database is waited out on the calling thread.
    pub fn allocate_task(&self) -> Result<usize, SessionError> {
        retry_busy_blocking(|| self.writer().allocate_task())
    }

    /// Record a running task that outlives this process. `Ok` means a
    /// later process will find it. An owner without a thread is an error.
    pub fn start_task(&self, task: &TaskRecord) -> Result<(), SessionError> {
        retry_busy_blocking(|| self.writer().start_task(task))
    }

    /// Save `lost` as the notification `owner` gets if this host ends
    /// before one of its tasks does. It is for a later host, which reads
    /// it when it opens the session. This host's agent is not shown it:
    /// the task's end replaces it ([`Self::finish_task`] under the same
    /// id), and that is what the agent is given.
    pub fn announce_task_loss(
        &self,
        owner: AgentId,
        lost: &AgentMessage,
    ) -> Result<(), SessionError> {
        retry_busy_blocking(|| self.writer().announce_task_loss(owner, lost))
    }

    /// End task `id` of `owner`: remove its record, if it has one, and
    /// save its notification in one transaction, then hold the
    /// notification as waiting for the owner's agent. On an error nothing
    /// happened. A task without a record, a sub-agent run for example,
    /// only has its notification saved.
    ///
    /// Tried once: a busy database reports [`SessionError::is_busy`], and
    /// the task's driver makes the write again without holding a thread.
    pub fn finish_task(
        &self,
        id: usize,
        owner: AgentId,
        notification: &AgentMessage,
    ) -> Result<(), SessionError> {
        self.writer().finish_task(id, owner, notification)
    }

    /// Every agent of the selected branch that something waits for, with
    /// what waits: the main agent first, then sub-agents by number. Reads
    /// no database, takes no log lock and waits for no write.
    pub fn all_waiting(&self) -> Vec<(AgentId, WaitingList)> {
        self.held().all_waiting()
    }

    /// Change `agent`'s pending input (see [`SessionLog::edit_input`]),
    /// and publish what that stored when it created a draft. Returns the
    /// text a withdrawal removed. `Ok` means the change is committed, and
    /// what waits for the agent reflects it. Written as [`Self::record`]
    /// writes.
    pub async fn edit_input(
        &self,
        agent: AgentId,
        edit: QueueEdit<'_>,
    ) -> Result<Option<String>, SessionError> {
        self.record(|log| log.edit_input(agent, edit)).await
    }

    /// Take the session's log lock. For a caller whose write spans awaits
    /// or needs to read first. Anything else calls [`Self::record`].
    pub async fn lock(&self) -> JournalGuard<'_> {
        JournalGuard {
            journal: self,
            log: self.0.log.lock().await,
        }
    }

    /// Take the log lock and [`JournalGuard::record`] one write.
    pub async fn record<T>(
        &self,
        write: impl FnMut(&mut SessionLog) -> Result<T, SessionError>,
    ) -> Result<T, SessionError> {
        self.lock().await.record(write).await
    }

    /// Publish what `log` committed since it was last published.
    fn publish(&self, log: &mut SessionLog) {
        if let Some((committed, at)) = log.take_committed() {
            self.send(Committed::Entries(committed, at));
        }
    }

    /// Send one item to the stream, if there is one.
    fn send(&self, item: Committed) {
        let stream = self.0.stream.lock().expect("journal stream mutex poisoned");
        if let Some(sink) = stream.as_ref() {
            let _ = sink.send(item);
        }
    }
}

impl JournalGuard<'_> {
    /// Run `write` on the log and publish what it committed, before the
    /// log lock can be released.
    ///
    /// A closed journal refuses, and `write` does not run. When `write`
    /// fails, what it had committed before the failure is still published.
    ///
    /// `write` runs again when it fails because the database is busy (see
    /// [`SessionError::is_busy`]) and has appended nothing, for as
    /// long as the module docs say. So it must leave nothing behind when
    /// it fails. One that had appended before it met a busy database is
    /// not run again, and fails with what it appended in place. The log
    /// lock is held across the pauses, so no other write comes between.
    pub async fn record<T>(
        &mut self,
        mut write: impl FnMut(&mut SessionLog) -> Result<T, SessionError>,
    ) -> Result<T, SessionError> {
        let tried = retry_busy(|| {
            // Entries that joined a draft count: they are appended too.
            let before = self.log.len();
            match self.attempt(&mut write) {
                Err(error) if error.is_busy() && self.log.len() == before => Err(error),
                done => Ok(done),
            }
        });
        tried.await.unwrap_or_else(Err)
    }

    /// One try of [`Self::record`].
    fn attempt<T>(
        &mut self,
        write: &mut impl FnMut(&mut SessionLog) -> Result<T, SessionError>,
    ) -> Result<T, SessionError> {
        // A write that reaches the store is refused there once the
        // session is closed. This refuses the ones that would not: an
        // entry that joins a draft, for example.
        self.journal.writer().ensure_writable()?;
        let value = write(&mut self.log);
        self.journal.publish(&mut self.log);
        value
    }
}

impl Deref for JournalGuard<'_> {
    type Target = SessionLog;

    fn deref(&self) -> &SessionLog {
        &self.log
    }
}

/// Append `message` to `agent`'s thread and return its position.
fn append_message(
    log: &mut SessionLog,
    agent: AgentId,
    message: &AgentMessage,
) -> Result<u64, SessionError> {
    let entry = AgentLog::of(log, agent)?.add_message(message.clone())?;
    Ok(entry.seq)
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
            let ended = retry_busy(|| {
                let mut writer = self.writer();
                let ended = writer.set_turn(agent, turn);
                if let Err(error) = &ended
                    && !error.is_busy()
                {
                    writer.fail(format!("the end of a turn could not be stored ({error})"));
                }
                ended
            })
            .await;
            // Exhausting the busy retry budget also ends the session.
            if let Err(error) = &ended {
                self.writer()
                    .fail(format!("the end of a turn could not be stored ({error})"));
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
        self.held().waiting(agent)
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

    /// The run starts at the main thread's current head. A sub-agent
    /// cannot spawn a sub-agent (the `agent` tool is removed from its
    /// toolset), so the parent is always the main thread.
    fn sub_agent_start<'a>(&'a self, start: &'a SubAgentStart) -> StoreFuture<'a, u64> {
        Box::pin(async move {
            let seq = self
                .record(|log| {
                    let parent_head = log.head().cloned().ok_or_else(|| {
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
                    )?;
                    Ok(entry.seq)
                })
                .await?;
            Ok(seq)
        })
    }

    fn sub_agent_response<'a>(
        &'a self,
        child: usize,
        message: &'a AgentMessage,
        outcome: &'a aj_agent::SubAgentOutcome,
        notification: Option<&'a AgentMessage>,
    ) -> StoreFuture<'a, bool> {
        Box::pin(async move {
            Ok(self
                .record(|log| log.append_subagent_response(child, message, outcome, notification))
                .await?)
        })
    }

    fn sub_agent_end<'a>(
        &'a self,
        _parent: AgentId,
        child: usize,
        conclusion: SubAgentConclusion,
        report: &'a str,
        notification: Option<&'a AgentMessage>,
    ) -> StoreFuture<'a, Option<u64>> {
        Box::pin(async move {
            let seq = self
                .record(|log| {
                    let entry = log.append_subagent_end(child, conclusion, report, notification)?;
                    Ok(entry.map(|entry| entry.seq))
                })
                .await?;
            Ok(seq)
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
                    let entry = AgentLog::of(log, agent)?.add_code_mode_store(writes.clone())?;
                    Ok(entry.seq)
                })
                .await?;
            Ok(seq)
        })
    }
}

#[cfg(test)]
mod tests {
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
        AgentLog, LogEntry, LogEntryKind, SessionLog, SessionSettings,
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
            self.journal.sub_agent_start(&start).await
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
            AgentLog::main(&mut guard)
                .add_message(user_msg("materialize"))
                .expect("initial punctuation");
        }
        fail_sqlite_commits(&mut *log.lock().await);
        let (failure_signal, mut failures) = tokio::sync::oneshot::channel();
        log.lock().await.install_failure_signal(failure_signal);
        let journal = Journal::new(Arc::clone(&log));
        let _events = journal.stream();
        let message = user_msg("fails partially");

        journal
            .message(AgentId::Main, &message)
            .await
            .expect_err("first append fails");
        let reported = failures.try_recv().expect("first failure signal");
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

    #[tokio::test]
    async fn a_busy_commit_is_tried_again_until_the_database_is_free() {
        let (_dir, log) = fresh_log();
        let other = {
            let mut guard = log.lock().await;
            AgentLog::main(&mut guard)
                .add_message(user_msg("stored"))
                .expect("store the session");
            lock_database(&guard)
        };
        let journal = Journal::new(Arc::clone(&log));
        let mut events = journal.stream();
        // Held for longer than one try waits, so the first try is refused.
        let held = super::BUSY_WAIT * 6;
        let release = std::thread::spawn(move || {
            std::thread::sleep(held);
            other.execute_batch("COMMIT").expect("release the lock");
        });
        let started = std::time::Instant::now();
        journal
            .message(AgentId::Main, &user_msg("waits"))
            .await
            .expect("the commit lands");
        assert!(started.elapsed() >= held, "the commit did not have to wait");
        release.join().expect("release thread");

        // It landed once, and was published once.
        let guard = log.lock().await;
        assert!(guard.write_failure().is_none());
        assert_eq!(guard.last_seq(), 3);
        assert!(matches!(
            events.try_recv(),
            Ok(Committed::Entries(entries, _)) if entries.last_seq() == Some(3)
        ));
        assert!(events.try_recv().is_err());
        drop(guard);

        // An input is written the same way.
        let other = lock_database(&*log.lock().await);
        let release = std::thread::spawn(move || {
            std::thread::sleep(held);
            other.execute_batch("COMMIT").expect("release the lock");
        });
        let text = [aj_models::types::UserContent::text("queued")];
        let edit = aj_agent::queue::QueueEdit::FollowUp(&text);
        let edited = journal.edit_input(AgentId::Main, edit).await;
        edited.expect("the input is saved");
        release.join().expect("release thread");
        assert!(journal.waiting(AgentId::Main).input().is_some());
    }

    /// Every kind of write a hosted session makes beside its entries is
    /// refused by a busy database after one short try, changes nothing,
    /// and lands when it is made again.
    #[tokio::test(start_paused = true)]
    async fn a_busy_label_turn_end_and_task_record_are_tried_again() {
        let (dir, log) = fresh_log();
        {
            let mut guard = log.lock().await;
            AgentLog::main(&mut guard)
                .add_message(user_msg("stored"))
                .expect("store the session");
        }
        let journal = Journal::new(Arc::clone(&log));
        let path = log.lock().await.path().to_owned();
        // Holds the database for the first try of `write` and lets go
        // after it, so the second try is the one that lands.
        let busy_once = |write: &mut dyn FnMut() -> Result<(), crate::SessionError>| {
            let other = rusqlite::Connection::open(&path).expect("open the database");
            other.execute_batch("BEGIN IMMEDIATE").expect("take it");
            let started = std::time::Instant::now();
            let refused = write().expect_err("the database is held");
            assert!(refused.is_busy(), "{refused}");
            assert!(started.elapsed() < crate::sqlite::BUSY_TIMEOUT / 2);
            other.execute_batch("COMMIT").expect("let go");
            Err(refused)
        };

        let mut tries = 0;
        let label = journal.record(|log| {
            tries += 1;
            let mut set = || log.set_tag(Some("label"));
            if tries == 1 {
                busy_once(&mut set)
            } else {
                set()
            }
        });
        label.await.expect("the label is stored");
        assert_eq!(tries, 2);

        // The journal makes these two writes again itself. The database
        // is held for longer than one try waits, so the first is refused.
        let held = super::BUSY_WAIT * 2;
        let hold = || {
            let other = rusqlite::Connection::open(&path).expect("open the database");
            other.execute_batch("BEGIN IMMEDIATE").expect("take it");
            let release = std::thread::spawn(move || {
                std::thread::sleep(held);
                other.execute_batch("COMMIT").expect("let go");
            });
            (std::time::Instant::now(), release)
        };

        let (started, release) = hold();
        let ended = journal.set_turn(AgentId::Main, crate::TurnState::Idle);
        ended.await.expect("the turn's end is stored");
        assert!(started.elapsed() >= held, "the write did not have to wait");
        release.join().expect("release thread");
        assert_eq!(journal.turn(AgentId::Main), crate::TurnState::Idle);

        let (started, release) = hold();
        assert_eq!(journal.allocate_task().expect("the task id is stored"), 1);
        assert!(started.elapsed() >= held, "the write did not have to wait");
        release.join().expect("release thread");
        assert_eq!(log.lock().await.last_task_id().expect("read"), 1);

        let id = log.lock().await.session_id().to_owned();
        let sessions = ProjectSessions::new(dir.path().join("sessions"));
        let label = sessions.read_tag(&id).expect("read the label");
        assert_eq!(label.as_deref(), Some("label"));
    }

    /// What waits for an agent and the state of a turn are answered from
    /// memory while a write holds the session's connection.
    #[tokio::test]
    async fn what_waits_and_a_turn_state_are_read_while_the_connection_is_held() {
        let (_dir, log) = fresh_log();
        {
            let mut guard = log.lock().await;
            AgentLog::main(&mut guard)
                .add_message(user_msg("stored"))
                .expect("store the session");
        }
        let journal = Journal::new(Arc::clone(&log));
        let text = [aj_models::types::UserContent::text("queued")];
        let edit = aj_agent::queue::QueueEdit::FollowUp(&text);
        journal.edit_input(AgentId::Main, edit).await.expect("save");

        let writing = journal.0.writer.lock().expect("the connection");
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

    #[tokio::test(start_paused = true)]
    async fn a_commit_still_busy_after_the_bound_fails_and_leaves_the_log_writable() {
        let (_dir, log) = fresh_log();
        let (failure_signal, mut failures) = tokio::sync::oneshot::channel();
        let other = {
            let mut guard = log.lock().await;
            AgentLog::main(&mut guard)
                .add_message(user_msg("stored"))
                .expect("store the session");
            guard.install_failure_signal(failure_signal);
            lock_database(&guard)
        };
        let journal = Journal::new(Arc::clone(&log));
        let mut events = journal.stream();
        let started = tokio::time::Instant::now();
        let refused = journal
            .message(AgentId::Main, &user_msg("refused"))
            .await
            .expect_err("still busy");
        let refused = refused
            .downcast_ref::<crate::SessionError>()
            .expect("the log's own error");
        assert!(refused.is_busy(), "{refused}");
        // The pauses between tries are what the clock here counts.
        let waited = started.elapsed();
        let longest_pause = super::BUSY_PAUSE.1;
        assert!(
            waited <= super::BUSY_PATIENCE && waited + longest_pause > super::BUSY_PATIENCE,
            "tried for {waited:?}"
        );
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
            let seeded = AgentLog::main(&mut guard).add_message(user_msg("hi"));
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

    #[tokio::test]
    async fn user_message_appends_to_empty_user_thread() {
        // First user message on a fresh thread anchors at the
        // SystemPrompt root entry.
        let (_dir, log) = fresh_log();
        let agent = TestAgent::new(&log);

        agent
            .message(AgentId::Main, user_msg("hi"))
            .await
            .expect("emit");

        let log_guard = log.lock().await;
        let head = log_guard
            .latest_leaf(AgentId::Main)
            .expect("main-thread head exists after emit");
        let convo = log_guard.all().linearize(&head, AgentId::Main);
        let last = convo
            .messages(TaskNotification::as_stored)
            .pop()
            .expect("at least one message");
        assert!(matches!(last, Message::User(_)));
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
            let ended = turns.sub_agent_end(AgentId::Main, n, conclusion, "report", None);
            ended.await.expect("end the run");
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
            agent.journal.set_turn(main, crate::TurnState::Idle).await,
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
    async fn assistant_message_appends_to_user_thread() {
        let (_dir, log) = fresh_log();
        {
            let mut log_guard = log.lock().await;
            let mut view = AgentLog::main(&mut log_guard);
            view.add_message(user_msg("hi")).expect("user msg");
        }

        let agent = TestAgent::new(&log);

        agent
            .message(AgentId::Main, assistant_text("hello"))
            .await
            .expect("emit");

        let log_guard = log.lock().await;
        let head = log_guard
            .latest_leaf(AgentId::Main)
            .expect("main-thread head exists");
        let convo = log_guard.all().linearize(&head, AgentId::Main);
        let last = convo
            .messages(TaskNotification::as_stored)
            .pop()
            .expect("at least one message");
        assert!(matches!(last, Message::Assistant(_)));
    }

    #[tokio::test]
    async fn assistant_account_reaches_the_durable_log() {
        let (dir, log) = fresh_log();
        {
            let mut log_guard = log.lock().await;
            let mut view = AgentLog::main(&mut log_guard);
            view.add_message(user_msg("hi")).expect("user msg");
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
    async fn tool_result_message_appends_to_user_thread() {
        let (_dir, log) = fresh_log();
        {
            let mut log_guard = log.lock().await;
            let mut view = AgentLog::main(&mut log_guard);
            view.add_message(user_msg("hi")).expect("u");
            // Assistant message carrying a tool call.
            let assistant = AgentMessage::wire(Message::Assistant(AssistantMessage {
                content: vec![AssistantContent::ToolCall(aj_models::types::ToolCall {
                    is_raw: false,
                    id: "tu-1".into(),
                    name: "ping".into(),
                    arguments: serde_json::json!({}),
                })],
                ..AssistantMessage::empty()
            }));
            view.add_message(assistant).expect("a");
        }

        let agent = TestAgent::new(&log);

        agent
            .message(AgentId::Main, tool_result("tu-1", "ping", "pong"))
            .await
            .expect("emit tool result");

        let log_guard = log.lock().await;
        let entries: Vec<_> = log_guard
            .all()
            .entries_in_order()
            .into_iter()
            .cloned()
            .collect();
        let last = entries.last().expect("log has entries");
        match &last.entry {
            LogEntryKind::Message { message: m } => match m.as_stored_wire() {
                Some(Message::ToolResult(tr)) => {
                    assert_eq!(tr.tool_call_id, "tu-1");
                    assert!(!tr.is_error);
                }
                other => panic!("expected ToolResult wire message, got {other:?}"),
            },
            other => panic!("expected Message entry, got {other:?}"),
        }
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
            let mut view = AgentLog::main(&mut log_guard);
            view.add_message(user_msg("hi")).expect("u");
            view.add_message(assistant_text("ack")).expect("a");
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
            agent.journal.sub_agent_end(
                AgentId::Main,
                child,
                SubAgentConclusion::Failed,
                report,
                Some(notice),
            )
        };
        agent
            .message(AgentId::Sub(1), assistant_text("partial"))
            .await
            .expect("emit assistant");

        let notice = aj_agent::interrupted_run_notice(1);
        let before = persistence.committed_writes();
        let ended = end(1, "sub-agent failed: boom", &notice)
            .await
            .expect("store the end");
        assert!(ended.is_some(), "the end has an entry of its own");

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
            let mut view = AgentLog::main(&mut log_guard);
            view.add_message(user_msg("hi")).expect("u");
            view.add_message(assistant_text("ack")).expect("a");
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

        let err = agent
            .message(AgentId::Sub(2), assistant_text("done"))
            .await
            .expect_err("emit should fail when sub-agent thread is empty");
        assert!(err.to_string().contains("no head entry"));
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
                Committed::Event { event, .. } => out.push(Sent::Event(event)),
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
                Committed::Event { .. } => (Vec::new(), Vec::new()),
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
                Committed::Event { .. } => ("event", Vec::new()),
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
        assert!(ended.await.is_err(), "a turn's end was stored");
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
                        log.append(
                            AgentId::Main,
                            LogEntryKind::Message {
                                message: user_msg(text),
                            },
                        )?;
                    }
                    if fail {
                        crate::log::test_support::fail_sqlite_commits(log);
                        log.append(
                            AgentId::Main,
                            LogEntryKind::Message {
                                message: user_msg("refused"),
                            },
                        )?;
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
