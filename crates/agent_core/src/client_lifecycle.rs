//! Shared lifecycle state and disconnect settlement for stateful `AgentClient` implementations.

use nmd_base::id::ExternalChatId;
use tokio::sync::mpsc;

use crate::active_turn::{ActiveTurn, ActiveTurnSlot};
use crate::agent_client::ClientEvent;
use crate::error::ChatError;
use crate::interaction_bridge::PendingInteractionMap;

/// Common lifecycle, active session, active turn, and pending interaction state embedded inside
/// mutex-guarded client cores (`CodexClient`, `DshClient`, `ClaudeClient`).
pub struct ClientSessionCore<M, K> {
    client_name: &'static str,
    pub initialized: bool,
    pub closed: bool,
    pub active_session_id: Option<String>,
    pub active_turn: ActiveTurnSlot<M>,
    pub pending_interactions: PendingInteractionMap<K>,
}

impl<M, K> ClientSessionCore<M, K> {
    pub fn new(client_name: &'static str) -> Self {
        Self {
            client_name,
            initialized: false,
            closed: false,
            active_session_id: None,
            active_turn: ActiveTurnSlot::new(),
            pending_interactions: PendingInteractionMap::new(),
        }
    }

    /// Returns `true` when the client is initialized and has not been closed.
    pub fn is_ready(&self) -> bool {
        !self.closed && self.initialized
    }

    /// Fails with `not_ready` if the client has been closed.
    pub fn require_open(&self) -> Result<(), ChatError> {
        if self.closed {
            return Err(ChatError::not_ready(format!(
                "{} client is closed",
                self.client_name
            )));
        }

        Ok(())
    }

    /// Fails with `not_ready` if the client is closed or not yet initialized.
    pub fn require_initialized(&self) -> Result<(), ChatError> {
        self.require_open()?;

        if !self.initialized {
            return Err(ChatError::not_ready(format!(
                "{} client is not initialized",
                self.client_name
            )));
        }

        Ok(())
    }

    /// Verifies the client is still open and marks it as initialized.
    pub fn mark_initialized(&mut self) -> Result<(), ChatError> {
        self.require_open()?;
        self.initialized = true;
        Ok(())
    }

    /// Returns the currently bound active session ID if non-empty.
    pub fn active_session_id(&self) -> Option<&str> {
        self.active_session_id
            .as_deref()
            .filter(|id| !id.is_empty())
    }

    /// Resolves the bound active session ID, falling back to `external_chat_id`.
    pub fn resolve_session_id(&self, external_chat_id: &ExternalChatId) -> String {
        self.active_session_id()
            .map(str::to_string)
            .unwrap_or_else(|| external_chat_id.as_str().to_string())
    }

    /// Cancels all pending interactive prompts and takes the active turn for lock-free disconnect
    /// settlement, returning `(active_turn, should_emit_disconnected)`.
    pub fn prepare_disconnect(&mut self) -> (Option<ActiveTurn<M>>, bool) {
        self.pending_interactions.cancel_all();
        (self.active_turn.take(), !self.closed)
    }

    /// Transitions the client to closed once, cancelling pending interactions and taking the
    /// active turn. Returns `None` if already closed.
    pub fn begin_close(&mut self) -> Option<Option<ActiveTurn<M>>> {
        if self.closed {
            return None;
        }

        self.closed = true;
        self.pending_interactions.cancel_all();
        Some(self.active_turn.take())
    }
}

/// Settles an unexpected backend disconnect outside any state lock by failing any in-flight turn
/// with `ChatError::not_ready` and emitting `ClientEvent::Disconnected` unless already closed.
pub fn settle_disconnect<M>(
    active_turn: Option<ActiveTurn<M>>,
    should_emit: bool,
    reason: String,
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
) {
    if let Some(turn) = active_turn {
        turn.finish_error(ChatError::not_ready(reason.clone()));
    }

    if should_emit {
        let _ = events_tx.send(ClientEvent::Disconnected { reason });
    }
}

#[cfg(test)]
mod tests {
    use nmd_base::error::DomainErrorCode;
    use tokio::sync::oneshot;

    use super::*;

    #[test]
    fn lifecycle_guards_and_session_resolution() {
        let mut core = ClientSessionCore::<(), String>::new("Codex");
        assert!(!core.is_ready());
        assert!(core.require_open().is_ok());

        let err = core.require_initialized().expect_err("not initialized");
        assert_eq!(err.code(), DomainErrorCode::NotReady);
        assert_eq!(err.user_message(), "Codex client is not initialized");

        core.mark_initialized().expect("mark initialized");
        assert!(core.is_ready());
        assert!(core.require_initialized().is_ok());

        let fallback = ExternalChatId::from("ext-1");
        assert_eq!(core.resolve_session_id(&fallback), "ext-1");

        core.active_session_id = Some("bound-1".to_string());
        assert_eq!(core.resolve_session_id(&fallback), "bound-1");

        assert!(core.begin_close().is_some());
        assert!(!core.is_ready());
        assert!(core.begin_close().is_none());

        let closed_err = core.require_open().expect_err("closed");
        assert_eq!(closed_err.code(), DomainErrorCode::NotReady);
        assert_eq!(closed_err.user_message(), "Codex client is closed");
        assert_eq!(
            core.mark_initialized().expect_err("closed").user_message(),
            "Codex client is closed"
        );
    }

    #[tokio::test]
    async fn disconnect_cancels_interactions_fails_turn_and_respects_closed_state() {
        let mut core = ClientSessionCore::<(), String>::new("DeepSeek Harness");
        let waiter = core.active_turn.try_begin((), "busy").expect("begin turn");
        let (cancel_tx, mut cancel_rx) = oneshot::channel();
        core.pending_interactions
            .insert("req-1".to_string(), cancel_tx);

        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        let (active_turn, should_emit) = core.prepare_disconnect();
        assert!(should_emit);
        assert!(cancel_rx.try_recv().is_ok());

        settle_disconnect(
            active_turn,
            should_emit,
            "process died".to_string(),
            &events_tx,
        );

        let err = waiter
            .await_outcome("dropped")
            .await
            .expect_err("turn should fail");
        assert_eq!(err.code(), DomainErrorCode::NotReady);
        assert_eq!(err.user_message(), "process died");

        assert!(matches!(
            events_rx.try_recv(),
            Ok(ClientEvent::Disconnected { reason }) if reason == "process died"
        ));

        // Once closed, prepare_disconnect suppresses Disconnected emission.
        assert!(core.begin_close().is_some());
        let (active_turn, should_emit) = core.prepare_disconnect();
        assert!(active_turn.is_none());
        assert!(!should_emit);

        settle_disconnect(
            active_turn,
            should_emit,
            "after close".to_string(),
            &events_tx,
        );

        assert!(events_rx.try_recv().is_err());
    }
}
