//! The session's store as an agent sees it.
//!
//! An agent that wants something stored asks through [`SessionStore`],
//! names the agent whose thread it is for, and waits for the answer. Only
//! then does it take the thing into its transcript. It announces nothing
//! of it on its event bus: whoever reads the session is given the entry.
//! A call that fails has stored nothing. The agent then leaves its memory
//! as it was and ends the turn with [`crate::TurnError::Fatal`].
//!
//! The store also owns what waits for an agent: input a host accepted
//! while the agent was busy, and the notifications of its ended tasks. The
//! agent holds no queue. At a drain point it asks the store to take what
//! waits, and gets back the message each item became, already stored.
//!
//! A session implements the trait and hands it to its main agent, which
//! shares it with every sub-agent it spawns.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;

use crate::error::BoxError;
use crate::events::{AgentId, AgentSettings};
use crate::message::AgentMessage;
use crate::queue::{WaitingKind, WaitingList};

/// The answer to a store call. `Ok` means the commit landed.
pub type StoreFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, BoxError>> + Send + 'a>>;

/// A commit the store refused inside a tool call. A tool returns it as
/// its error unchanged, and the runtime then fails the turn with
/// [`crate::TurnError::Fatal`] instead of handing the model a tool error.
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
pub(crate) struct Refused(pub BoxError);

/// The start of sub-agent `child`'s run, as it is stored.
#[derive(Debug, Clone)]
pub struct SubAgentStart {
    pub child: usize,
    pub task: String,
    pub tool_name: String,
    pub call_id: Option<String>,
    pub background: bool,
    pub settings: AgentSettings,
    /// Frozen parent message endpoint, including the spawning response.
    /// None starts a fresh conversation.
    pub parent_context: Option<String>,
}

/// How a sub-agent's run ended, as it is stored.
#[derive(Debug, Clone, Copy)]
pub enum RunEnd<'a> {
    /// With the child's final response, which must end its turn. The
    /// response is stored on the child's thread ahead of the end record,
    /// whose report and conclusion the store reads from it (see
    /// [`crate::sub_agent_outcome`]).
    Reported(&'a AgentMessage),
    /// Without a report. The text says why.
    Failed(&'a str),
}

/// How a turn ended, as its agent tells the store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnEnd {
    /// The turn ran to its end.
    Finished,
    /// An error ended the turn.
    Failed,
    /// The turn was cancelled. Its agent waits for the user from here on.
    Cancelled,
}

/// The committed spawn and the context the new child starts from.
pub struct SubAgentStarted {
    pub seq: u64,
    pub context: Vec<AgentMessage>,
}

/// What an agent stores, one method per kind. Every method returns once
/// its commit landed. Positions identify the session's order of commits.
pub trait SessionStore: Send + Sync {
    /// Note that `agent` runs a turn from now on. This stores nothing: the
    /// turn's first entry stores it as open.
    fn turn_started(&self, agent: AgentId) -> StoreFuture<'_, ()>;

    /// Store that `agent`'s turn ended, and how. After a cancelled turn
    /// the agent waits for the user: what is accepted for it is stored
    /// and waits, and no turn starts for it by itself. An error means
    /// the end is not stored, and the session ends over it.
    fn turn_ended(&self, agent: AgentId, end: TurnEnd) -> StoreFuture<'_, ()>;

    /// Store a finished message on `agent`'s thread.
    fn message<'a>(&'a self, agent: AgentId, message: &'a AgentMessage) -> StoreFuture<'a, u64>;

    /// Store the start of a sub-agent run, which starts the run's thread.
    fn sub_agent_start<'a>(&'a self, start: &'a SubAgentStart) -> StoreFuture<'a, SubAgentStarted>;

    /// Store that sub-agent `child`'s run ended, and how, with
    /// `notification` waiting for the agent that spawned it, in one commit.
    /// A run ends once: an error for a run that ended already, and for a
    /// child that has no run.
    fn sub_agent_end<'a>(
        &'a self,
        child: usize,
        end: RunEnd<'a>,
        notification: Option<&'a AgentMessage>,
    ) -> StoreFuture<'a, ()>;

    /// Store the writes of one Code Mode execution on `agent`'s thread.
    fn code_mode_store<'a>(
        &'a self,
        agent: AgentId,
        writes: &'a BTreeMap<String, serde_json::Value>,
    ) -> StoreFuture<'a, u64>;

    /// What waits for `agent` now. This reads no database, so an agent can
    /// ask at every round.
    fn waiting(&self, agent: AgentId) -> WaitingList;

    /// Take the oldest item of `kind` that waits for `agent`: store the
    /// message it becomes on the agent's thread and stop holding it as
    /// waiting, in one commit. Returns that message, or `None` when
    /// nothing of the kind waits. On an error the item still waits.
    fn take_waiting(
        &self,
        agent: AgentId,
        kind: WaitingKind,
    ) -> StoreFuture<'_, Option<AgentMessage>>;
}

#[cfg(any(test, feature = "test-support"))]
pub use memory::{MemoryStore, Stored};

#[cfg(any(test, feature = "test-support"))]
mod memory {
    use std::collections::{BTreeMap, HashMap};
    use std::sync::{Arc, Mutex, MutexGuard};

    use aj_models::types::{Message, ToolResultMessage, UserContent};

    use super::{RunEnd, SessionStore, StoreFuture, SubAgentStart, SubAgentStarted, TurnEnd};
    use crate::error::BoxError;
    use crate::events::{AgentId, SubAgentConclusion};
    use crate::message::{AgentMessage, AgentMessageKind, TaskNotification};
    use crate::queue::{QueueEdit, Waiting, WaitingKind, WaitingList};
    use crate::tool::TaskId;
    use crate::{RecordedTask, TaskStore};

    /// One thing an agent stored through a [`MemoryStore`].
    #[derive(Debug, Clone)]
    pub enum Stored {
        Message {
            agent: AgentId,
            message: AgentMessage,
        },
        SubAgentStart(SubAgentStart),
        SubAgentEnd {
            child: usize,
            conclusion: SubAgentConclusion,
            report: String,
        },
        CodeMode {
            agent: AgentId,
            writes: BTreeMap<String, serde_json::Value>,
        },
    }

    type Watch = Arc<dyn Fn(&Stored) + Send + Sync>;

    #[derive(Default)]
    struct Inner {
        waiting: Mutex<HashMap<AgentId, WaitingList>>,
        stored: Mutex<Vec<Stored>>,
        watch: Mutex<Option<Watch>>,
        tasks: Mutex<BTreeMap<TaskId, RecordedTask>>,
        last_task: std::sync::atomic::AtomicUsize,
    }

    /// A store that holds in memory what it is given and what waits. For
    /// an agent or a task registry a test drives without a session, and
    /// for reading back what the agent stored. Clones share one store.
    #[derive(Clone, Default)]
    pub struct MemoryStore(Arc<Inner>);

    impl MemoryStore {
        fn lock(&self) -> MutexGuard<'_, HashMap<AgentId, WaitingList>> {
            self.0.waiting.lock().expect("memory store mutex poisoned")
        }

        /// Hold `item` as stored and return its position, from `1`.
        fn store(&self, item: Stored) -> u64 {
            let position = {
                let mut stored = self.0.stored.lock().expect("memory store mutex poisoned");
                stored.push(item.clone());
                u64::try_from(stored.len()).expect("fits u64")
            };
            let watch = self.0.watch.lock().expect("memory store mutex poisoned");
            if let Some(watch) = watch.as_ref() {
                watch(&item);
            }
            position
        }

        /// Everything stored so far, in the order it was stored.
        pub fn stored(&self) -> Vec<Stored> {
            let stored = self.0.stored.lock().expect("memory store mutex poisoned");
            stored.clone()
        }

        /// Every message stored so far with the agent it was stored for,
        /// in the order they were stored.
        pub fn messages(&self) -> Vec<(AgentId, AgentMessage)> {
            let stored = self.stored().into_iter();
            stored
                .filter_map(|item| match item {
                    Stored::Message { agent, message } => Some((agent, message)),
                    _ => None,
                })
                .collect()
        }

        /// Every tool result stored so far with the agent whose call it
        /// answers, in the order they were stored: of a call a response
        /// made, and of a call nested in a Code Mode cell.
        pub fn tool_results(&self) -> Vec<(AgentId, ToolResultMessage)> {
            let messages = self.messages().into_iter();
            messages
                .filter_map(|(agent, message)| match message.kind {
                    AgentMessageKind::Wire(Message::ToolResult(result)) => Some((agent, result)),
                    AgentMessageKind::ToolActivity(activity) => match activity.message {
                        Message::ToolResult(result) => Some((agent, result)),
                        _ => None,
                    },
                    _ => None,
                })
                .collect()
        }

        /// The tasks recorded here that have not ended, so a test can stop
        /// what it started.
        pub fn recorded_tasks(&self) -> Vec<RecordedTask> {
            let tasks = self.0.tasks.lock().expect("memory store mutex poisoned");
            tasks.values().cloned().collect()
        }

        /// Call `watch` with each thing stored from now on, before the
        /// call that stores it returns. A test that also listens to a bus
        /// reads the order of what was stored and what was announced
        /// from one list this way.
        pub fn watch(&self, watch: impl Fn(&Stored) + Send + Sync + 'static) {
            *self.0.watch.lock().expect("memory store mutex poisoned") = Some(Arc::new(watch));
        }

        /// Change `agent`'s pending input as a host does. Returns the text
        /// a withdrawal removed.
        pub fn edit(&self, agent: AgentId, edit: QueueEdit<'_>) -> Option<String> {
            let mut held = self.lock();
            let list = held.entry(agent).or_default();
            let before = list.input();
            let (after, taken) = edit.apply(before.clone());
            match (before, after) {
                (_, Some((kind, input))) => list.put(Waiting::Input(kind, input)),
                (Some((_, input)), None) => list.remove(&input.id),
                (None, None) => {}
            }
            taken
        }

        /// Queue `text` for `agent` as a follow-up.
        pub fn follow_up(&self, agent: AgentId, text: &str) {
            self.edit(agent, QueueEdit::FollowUp(&[UserContent::text(text)]));
        }

        /// Queue `text` for `agent` as steering.
        pub fn steer(&self, agent: AgentId, text: &str) {
            self.edit(agent, QueueEdit::Steer(text));
        }

        /// Hold `notification` as waiting for `owner`.
        pub fn notify(&self, owner: AgentId, notification: AgentMessage) {
            let mut held = self.lock();
            let list = held.entry(owner).or_default();
            list.put(Waiting::TaskNotification(notification));
        }

        /// The task notifications that wait for `owner`, oldest first.
        pub fn notifications(&self, owner: AgentId) -> Vec<TaskNotification> {
            let notification = |item: &Waiting| match item {
                Waiting::TaskNotification(AgentMessage {
                    kind: AgentMessageKind::TaskNotification(notification),
                    ..
                }) => Some(notification.clone()),
                _ => None,
            };
            let waiting = self.waiting(owner);
            waiting.iter().filter_map(notification).collect()
        }

        /// Stop holding the item with this id, which became a message.
        pub fn delivered(&self, agent: AgentId, id: &str) {
            if let Some(list) = self.lock().get_mut(&agent) {
                list.remove(id);
            }
        }
    }

    impl SessionStore for MemoryStore {
        fn turn_started(&self, _: AgentId) -> StoreFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }

        fn turn_ended(&self, _: AgentId, _: TurnEnd) -> StoreFuture<'_, ()> {
            Box::pin(async { Ok(()) })
        }

        fn message<'a>(
            &'a self,
            agent: AgentId,
            message: &'a AgentMessage,
        ) -> StoreFuture<'a, u64> {
            let message = message.clone();
            Box::pin(async move { Ok(self.store(Stored::Message { agent, message })) })
        }

        fn sub_agent_start<'a>(
            &'a self,
            start: &'a SubAgentStart,
        ) -> StoreFuture<'a, SubAgentStarted> {
            Box::pin(async move {
                let mut context = Vec::new();
                if let Some(endpoint) = &start.parent_context {
                    let stored = self.stored();
                    for entry in &stored {
                        if let Stored::Message {
                            agent: AgentId::Main,
                            message,
                        } = entry
                        {
                            context.push(message.clone());
                            if message.id() == endpoint {
                                break;
                            }
                        }
                    }
                    context.push(crate::inherited_context_boundary());
                }
                let seq = self.store(Stored::SubAgentStart(start.clone()));
                Ok(SubAgentStarted { seq, context })
            })
        }

        fn sub_agent_end<'a>(
            &'a self,
            child: usize,
            end: RunEnd<'a>,
            notification: Option<&'a AgentMessage>,
        ) -> StoreFuture<'a, ()> {
            Box::pin(async move {
                let stored = self.stored();
                let has = |wanted: &dyn Fn(&Stored) -> bool| stored.iter().any(wanted);
                if !has(
                    &|entry| matches!(entry, Stored::SubAgentStart(start) if start.child == child),
                ) {
                    return Err("sub-agent has no run".into());
                }
                if has(
                    &|entry| matches!(entry, Stored::SubAgentEnd { child: n, .. } if *n == child),
                ) {
                    return Err("sub-agent already has its end record".into());
                }
                let (conclusion, report) = match end {
                    RunEnd::Reported(response) => {
                        let outcome = crate::sub_agent_outcome(std::slice::from_ref(response))?;
                        self.store(Stored::Message {
                            agent: AgentId::Sub(child),
                            message: response.clone(),
                        });
                        (outcome.conclusion, outcome.text)
                    }
                    RunEnd::Failed(report) => (SubAgentConclusion::Failed, report.to_owned()),
                };
                self.store(Stored::SubAgentEnd {
                    child,
                    conclusion,
                    report,
                });
                // Sub-agents spawn none, so the parent is the main agent.
                if let Some(notification) = notification {
                    self.notify(AgentId::Main, notification.clone());
                }
                Ok(())
            })
        }

        fn code_mode_store<'a>(
            &'a self,
            agent: AgentId,
            writes: &'a BTreeMap<String, serde_json::Value>,
        ) -> StoreFuture<'a, u64> {
            let writes = writes.clone();
            Box::pin(async move { Ok(self.store(Stored::CodeMode { agent, writes })) })
        }

        fn waiting(&self, agent: AgentId) -> WaitingList {
            self.lock().get(&agent).cloned().unwrap_or_default()
        }

        fn take_waiting(
            &self,
            agent: AgentId,
            kind: WaitingKind,
        ) -> StoreFuture<'_, Option<AgentMessage>> {
            Box::pin(async move {
                let message = {
                    let mut held = self.lock();
                    let Some(list) = held.get_mut(&agent) else {
                        return Ok(None);
                    };
                    let Some(item) = list.next(kind).cloned() else {
                        return Ok(None);
                    };
                    list.remove(item.id());
                    item.into_message()
                };
                let message = Stored::Message { agent, message };
                self.store(message.clone());
                let Stored::Message { message, .. } = message else {
                    unreachable!("a message was stored");
                };
                Ok(Some(message))
            })
        }
    }

    impl TaskStore for MemoryStore {
        fn allocate(&self) -> Result<TaskId, BoxError> {
            use std::sync::atomic::Ordering::SeqCst;
            self.0
                .last_task
                .fetch_update(SeqCst, SeqCst, |last| last.checked_add(1))
                .map(|last| last + 1)
                .map_err(|_| "task ids exhausted".into())
        }

        fn record(&self, task: &RecordedTask) -> Result<(), BoxError> {
            let mut tasks = self.0.tasks.lock().expect("memory store mutex poisoned");
            self.0
                .last_task
                .fetch_max(task.id, std::sync::atomic::Ordering::SeqCst);
            tasks.insert(task.id, task.clone());
            Ok(())
        }

        fn finish(
            &self,
            id: TaskId,
            owner: AgentId,
            notice: &AgentMessage,
        ) -> Result<(), BoxError> {
            let mut tasks = self.0.tasks.lock().expect("memory store mutex poisoned");
            tasks.remove(&id);
            drop(tasks);
            self.notify(owner, notice.clone());
            Ok(())
        }
    }
}
