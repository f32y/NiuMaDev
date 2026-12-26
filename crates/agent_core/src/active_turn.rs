//! Shared single-active-turn slot and completion waiter for stateful agent clients.

use std::ops::{Deref, DerefMut};

use nmd_protocol::chat::ContextUsage;
use tokio::sync::oneshot;

use crate::agent_client::{PromptOutcome, PromptStopReason};
use crate::error::ChatError;

/// Receiver half for awaiting the completion of one active prompt turn.
pub struct ActiveTurnWaiter {
    rx: oneshot::Receiver<Result<PromptOutcome, ChatError>>,
}

impl ActiveTurnWaiter {
    /// Non-blocking check for an already-settled turn result, useful when a transport error races
    /// with a terminal status notification.
    pub fn try_recv(&mut self) -> Option<Result<PromptOutcome, ChatError>> {
        self.rx.try_recv().ok()
    }

    /// Awaits turn completion, returning `ChatError::not_ready` if the sender drops before
    /// delivering an outcome.
    pub async fn await_outcome(
        self,
        unexpected_drop_reason: &str,
    ) -> Result<PromptOutcome, ChatError> {
        match self.rx.await {
            Ok(result) => result,
            Err(_) => Err(ChatError::not_ready(unexpected_drop_reason)),
        }
    }
}

/// Owned handle to one in-flight prompt turn, pairing driver-specific metadata `M` with
/// cancellation state and the single-use completion channel.
pub struct ActiveTurn<M> {
    pub meta: M,
    cancel_requested: bool,
    responder: Option<oneshot::Sender<Result<PromptOutcome, ChatError>>>,
}

impl<M> ActiveTurn<M> {
    /// Returns whether cancellation has been requested for this turn.
    pub fn cancel_requested(&self) -> bool {
        self.cancel_requested
    }

    /// Marks this turn as having a pending cancellation request.
    pub fn request_cancel(&mut self) {
        self.cancel_requested = true;
    }

    /// Settles the turn with a `Result<PromptOutcome, ChatError>`.
    pub fn finish(mut self, result: Result<PromptOutcome, ChatError>) {
        if let Some(tx) = self.responder.take() {
            let _ = tx.send(result);
        }
    }

    /// Settles the turn with a successful `PromptOutcome`.
    pub fn finish_ok(self, stop_reason: PromptStopReason, usage: Option<ContextUsage>) {
        self.finish(Ok(PromptOutcome { stop_reason, usage }));
    }

    /// Settles the turn as cancelled.
    pub fn finish_cancelled(self, usage: Option<ContextUsage>) {
        self.finish_ok(PromptStopReason::Cancelled, usage);
    }

    /// Settles the turn with an error.
    pub fn finish_error(self, error: ChatError) {
        self.finish(Err(error));
    }
}

impl<M> Deref for ActiveTurn<M> {
    type Target = M;

    fn deref(&self) -> &Self::Target {
        &self.meta
    }
}

impl<M> DerefMut for ActiveTurn<M> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.meta
    }
}

/// Mutex-interior slot holding at most one active prompt turn for a stateful driver client.
pub struct ActiveTurnSlot<M> {
    current: Option<ActiveTurn<M>>,
}

impl<M> Default for ActiveTurnSlot<M> {
    fn default() -> Self {
        Self::new()
    }
}

impl<M> ActiveTurnSlot<M> {
    pub fn new() -> Self {
        Self { current: None }
    }

    pub fn is_active(&self) -> bool {
        self.current.is_some()
    }

    pub fn cancel_requested(&self) -> bool {
        self.current
            .as_ref()
            .is_some_and(ActiveTurn::cancel_requested)
    }

    pub fn as_ref(&self) -> Option<&ActiveTurn<M>> {
        self.current.as_ref()
    }

    pub fn as_mut(&mut self) -> Option<&mut ActiveTurn<M>> {
        self.current.as_mut()
    }

    pub fn meta(&self) -> Option<&M> {
        self.current.as_ref().map(|turn| &turn.meta)
    }

    pub fn meta_mut(&mut self) -> Option<&mut M> {
        self.current.as_mut().map(|turn| &mut turn.meta)
    }

    /// Starts a new active turn if the slot is idle, returning `ChatError::busy` when another turn
    /// is already running.
    pub fn try_begin(
        &mut self,
        meta: M,
        busy_message: &str,
    ) -> Result<ActiveTurnWaiter, ChatError> {
        if self.current.is_some() {
            return Err(ChatError::busy(busy_message));
        }

        let (tx, rx) = oneshot::channel();

        self.current = Some(ActiveTurn {
            meta,
            cancel_requested: false,
            responder: Some(tx),
        });

        Ok(ActiveTurnWaiter { rx })
    }

    /// Marks the active turn as cancel-requested and returns a mutable reference to it if present.
    pub fn request_cancel(&mut self) -> Option<&mut ActiveTurn<M>> {
        let turn = self.current.as_mut()?;
        turn.request_cancel();
        Some(turn)
    }

    /// Removes and returns the active turn so the caller can settle it outside any lock.
    pub fn take(&mut self) -> Option<ActiveTurn<M>> {
        self.current.take()
    }

    /// Drops the active turn without sending a result so an awaited waiter fails with `not_ready`.
    pub fn clear(&mut self) {
        self.current = None;
    }
}

#[cfg(test)]
mod tests {
    use nmd_base::error::DomainErrorCode;

    use super::*;

    #[tokio::test]
    async fn active_turn_slot_rejects_concurrent_turns_and_settles_outcomes() {
        let mut slot = ActiveTurnSlot::new();
        assert!(!slot.is_active());

        let waiter = slot
            .try_begin(42u32, "already busy")
            .expect("begin first turn");
        assert!(slot.is_active());
        assert_eq!(slot.meta(), Some(&42));

        let err = slot
            .try_begin(99u32, "already busy")
            .err()
            .expect("second turn rejected");
        assert_eq!(err.code(), DomainErrorCode::Busy);

        slot.request_cancel().expect("active turn");
        assert!(slot.cancel_requested());

        let turn = slot.take().expect("take active turn");
        assert!(!slot.is_active());
        assert!(turn.cancel_requested());
        turn.finish_cancelled(None);

        let outcome = waiter
            .await_outcome("unexpected drop")
            .await
            .expect("cancelled outcome");
        assert_eq!(outcome.stop_reason, PromptStopReason::Cancelled);
    }

    #[tokio::test]
    async fn unexpected_drop_returns_not_ready_error() {
        let mut slot = ActiveTurnSlot::new();
        let waiter = slot.try_begin((), "busy").expect("begin turn");
        slot.clear();

        let err = waiter
            .await_outcome("turn dropped unexpectedly")
            .await
            .expect_err("drop should fail with not_ready");
        assert_eq!(err.code(), DomainErrorCode::NotReady);
        assert_eq!(err.user_message(), "turn dropped unexpectedly");
    }
}
