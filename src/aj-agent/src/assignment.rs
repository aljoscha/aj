//! A foreground delegation outlives an interrupted child turn. Its caller
//! waits for one terminal report while the host can drive ordinary turns on
//! the retained child. Dropping the caller ends that ownership as well.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::{BoxError, SubAgentOutcome};

type Report = Result<SubAgentOutcome, BoxError>;

/// Live ownership of a foreground child by its parent's tool call.
pub struct ForegroundAssignment {
    lifetime: CancellationToken,
    initial_turn: CancellationToken,
    reply: Mutex<Option<oneshot::Sender<Report>>>,
    /// Set when the caller's tool call is gone (see [`AssignmentGuard`]).
    caller_gone: AtomicBool,
}

impl ForegroundAssignment {
    pub(crate) fn new(cancel: &CancellationToken) -> (Arc<Self>, oneshot::Receiver<Report>) {
        let lifetime = cancel.child_token();
        let initial_turn = lifetime.child_token();
        let (tx, rx) = oneshot::channel();
        (
            Arc::new(Self {
                lifetime,
                initial_turn,
                reply: Mutex::new(Some(tx)),
                caller_gone: AtomicBool::new(false),
            }),
            rx,
        )
    }

    /// Whether the caller is still waiting for this assignment.
    pub fn is_pending(&self) -> bool {
        !self.lifetime.is_cancelled()
            && self
                .reply
                .lock()
                .expect("assignment mutex poisoned")
                .is_some()
    }

    /// Whether the tool call that owned the child is gone: it returned, or
    /// it was dropped. The call stores the end of the child's run before
    /// it returns, so a run without one whose caller is gone was dropped
    /// and nothing of this assignment will end it.
    ///
    /// This is not the negation of [`Self::is_pending`]: a call that was
    /// cancelled or that took its report is no longer pending, and still
    /// has the run's end to store.
    pub fn caller_gone(&self) -> bool {
        self.caller_gone.load(Ordering::Acquire)
    }

    /// Interrupt only the initial turn. Host-driven continuations have their
    /// own turn tokens and are interrupted by their driver instead.
    pub fn interrupt(&self) {
        self.initial_turn.cancel();
    }

    /// End the assignment, including any host-driven continuation.
    pub fn cancel(&self) {
        self.lifetime.cancel();
    }

    /// A new turn belongs to the assignment, but interrupting it cannot cancel
    /// the assignment or its parent. Detached work never uses this token.
    pub fn turn_token(&self) -> CancellationToken {
        self.lifetime.child_token()
    }

    /// Whether the assignment was ended: by a cancel of the caller's turn
    /// or by a kill of the child.
    pub(crate) fn is_cancelled(&self) -> bool {
        self.lifetime.is_cancelled()
    }

    pub(crate) fn initial_token(&self) -> CancellationToken {
        self.initial_turn.clone()
    }

    // Reserve terminal delivery before publishing AgentEnd. The host can
    // wake independent pending work as soon as it observes that event.
    pub(crate) fn take_reply(&self) -> Option<oneshot::Sender<Report>> {
        self.reply.lock().expect("assignment mutex poisoned").take()
    }

    pub(crate) async fn wait(&self, reply: oneshot::Receiver<Report>) -> Report {
        tokio::select! {
            // An explicit kill wins if the report and kill are both ready.
            biased;
            _ = self.lifetime.cancelled() => Err("sub-agent assignment cancelled by user".into()),
            report = reply => report.map_err(|_| -> BoxError { "sub-agent assignment ended without a report".into() })?,
        }
    }
}

/// The parent tool future owns this guard. Its drop also reaches a child
/// continuation that the host is driving outside that future.
pub(crate) struct AssignmentGuard(pub Arc<ForegroundAssignment>);

impl Drop for AssignmentGuard {
    fn drop(&mut self) {
        let assignment = &self.0;
        assignment.cancel();
        assignment
            .reply
            .lock()
            .expect("assignment mutex poisoned")
            .take();
        assignment.caller_gone.store(true, Ordering::Release);
    }
}

/// A child turn may unwind or be dropped rather than returning through its
/// normal terminal path. Its parent must still get one result.
pub(crate) struct AssignmentTurnGuard(pub Option<Arc<ForegroundAssignment>>);

impl Drop for AssignmentTurnGuard {
    fn drop(&mut self) {
        if let Some(assignment) = &self.0
            && let Some(reply) = assignment.take_reply()
        {
            let _ = reply.send(Err("sub-agent continuation ended unexpectedly".into()));
        }
    }
}
