//! A foreground delegation outlives an interrupted child turn. Its caller
//! waits for one terminal report while the host can drive ordinary turns on
//! the retained child. After restart the host delivers the report durably
//! instead of returning through the lost call. Both use the same assignment
//! lifetime for interruption, cancellation and parent waiting.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::{BoxError, SubAgentOutcome};

type Report = Result<SubAgentOutcome, BoxError>;

enum Delivery {
    Call(Mutex<Option<oneshot::Sender<Report>>>),
    /// Released only after the run's end and report are committed.
    Host(CancellationToken),
}

/// Ownership of a foreground child by its parent. A live call receives the
/// report directly. A restored assignment is settled by its host.
pub struct ForegroundAssignment {
    lifetime: CancellationToken,
    initial_turn: CancellationToken,
    delivery: Delivery,
    /// Set when the caller dropped without settling its run (see [`AssignmentGuard`]).
    abandoned_call: AtomicBool,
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
                delivery: Delivery::Call(Mutex::new(Some(tx))),
                abandoned_call: AtomicBool::new(false),
            }),
            rx,
        )
    }

    pub(crate) fn restored() -> Arc<Self> {
        let lifetime = CancellationToken::new();
        Arc::new(Self {
            initial_turn: lifetime.child_token(),
            lifetime,
            delivery: Delivery::Host(CancellationToken::new()),
            abandoned_call: AtomicBool::new(false),
        })
    }

    /// Whether the parent is still waiting for this assignment.
    pub fn is_pending(&self) -> bool {
        !self.lifetime.is_cancelled()
            && match &self.delivery {
                Delivery::Call(reply) => reply.lock().expect("assignment mutex poisoned").is_some(),
                Delivery::Host(committed) => !committed.is_cancelled(),
            }
    }

    /// A restored assignment still awaiting its committed report.
    /// Unlike `is_pending`, cancellation does not erase the delivery obligation.
    pub fn needs_host_report(&self) -> bool {
        matches!(&self.delivery, Delivery::Host(committed) if !committed.is_cancelled())
    }

    /// Release a restored parent after the run's end and its report committed.
    pub fn report_committed(&self) {
        if let Delivery::Host(committed) = &self.delivery {
            committed.cancel();
        }
    }

    /// Wait for a restored assignment's durable report. A live call waits
    /// through its own reply channel instead.
    pub async fn wait_report(&self) {
        if let Delivery::Host(committed) = &self.delivery {
            committed.cancelled().await;
        }
    }

    /// Whether this assignment returns to its original tool call rather
    /// than notifying through a restored host. Retained agents keep this
    /// delivery origin after the call ends.
    pub fn returns_to_call(&self) -> bool {
        matches!(self.delivery, Delivery::Call(_))
    }

    /// Whether the caller dropped without settling the run. The store may
    /// already hold a successful end committed by the child.
    pub fn abandoned_call(&self) -> bool {
        self.abandoned_call.load(Ordering::Acquire)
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
    pub fn is_cancelled(&self) -> bool {
        self.lifetime.is_cancelled()
    }

    pub(crate) fn initial_token(&self) -> CancellationToken {
        self.initial_turn.clone()
    }

    // Reserve terminal delivery before publishing AgentEnd. The host can
    // wake independent pending work as soon as it observes that event.
    pub(crate) fn take_reply(&self) -> Option<oneshot::Sender<Report>> {
        match &self.delivery {
            Delivery::Call(reply) => reply.lock().expect("assignment mutex poisoned").take(),
            Delivery::Host(_) => None,
        }
    }

    pub(crate) async fn wait(&self, reply: oneshot::Receiver<Report>) -> Report {
        tokio::select! {
            // A committed success is immutable, even if cancellation arrived
            // before the caller was polled again. Uncommitted failures still
            // yield to an explicit kill.
            biased;
            report = reply => {
                let report = report.map_err(|_| -> BoxError { "sub-agent assignment ended without a report".into() })?;
                if report.is_err() && self.lifetime.is_cancelled() {
                    Err("sub-agent assignment cancelled by user".into())
                } else { report }
            }
            _ = self.lifetime.cancelled() => Err("sub-agent assignment cancelled by user".into()),
        }
    }
}

/// The parent tool future owns this guard. Its drop also reaches a child
/// continuation that the host is driving outside that future.
pub(crate) struct AssignmentGuard(Option<Arc<ForegroundAssignment>>);

impl AssignmentGuard {
    pub(crate) fn new(assignment: Arc<ForegroundAssignment>) -> Self {
        Self(Some(assignment))
    }

    pub(crate) fn settled(&mut self) {
        if let Some(assignment) = self.0.take() {
            assignment.take_reply();
        }
    }
}

impl Drop for AssignmentGuard {
    fn drop(&mut self) {
        if let Some(assignment) = &self.0 {
            assignment.cancel();
            assignment.take_reply();
            assignment.abandoned_call.store(true, Ordering::Release);
        }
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
