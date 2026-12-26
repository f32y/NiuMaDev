//! Epoch-guarded coordinator for automatic session title generation and fallback reconciliation.

use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::agent_client::{normalize_chat_title, provisional_title_from_prompt};

/// Ticket returned when a title generation or reconciliation run starts under a monotonic epoch.
pub struct TitleGenerationTicket {
    pub epoch: u64,
    pub cancel_rx: oneshot::Receiver<()>,
}

/// Coordinates automatic session title generation, cancellation on manual rename or reset,
/// provisional-title fallback selection, and shutdown across agent clients.
#[derive(Default)]
pub struct TitleGenerationCoordinator {
    closed: bool,
    in_flight: bool,
    epoch: u64,
    has_emitted_title: bool,
    cancel_tx: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<()>>,
}

impl TitleGenerationCoordinator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Derives a normalized provisional fallback title from `raw_prompt`, returning `None` when
    /// the prompt is empty or unsuitable for automatic naming.
    pub fn provisional_title(raw_prompt: &str) -> Option<String> {
        provisional_title_from_prompt(raw_prompt)
    }

    /// Normalizes a generated title candidate or falls back to `provisional` when absent or empty.
    pub fn resolve_title_or_provisional(
        generated: Option<&str>,
        provisional: Option<String>,
    ) -> Option<String> {
        generated
            .map(normalize_chat_title)
            .filter(|val| !val.is_empty())
            .or(provisional)
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }

    pub fn is_in_flight(&self) -> bool {
        self.in_flight
    }

    pub fn has_emitted_title(&self) -> bool {
        self.has_emitted_title
    }

    /// Returns whether `epoch` still matches the active session state and the client is open.
    pub fn is_current(&self, epoch: u64) -> bool {
        !self.closed && self.epoch == epoch
    }

    /// Begins a single in-flight title run if open and no run is already active.
    pub fn try_begin(&mut self) -> Option<TitleGenerationTicket> {
        if self.closed || self.in_flight {
            return None;
        }

        self.in_flight = true;
        let (cancel_tx, cancel_rx) = oneshot::channel();
        self.cancel_tx = Some(cancel_tx);

        Some(TitleGenerationTicket {
            epoch: self.epoch,
            cancel_rx,
        })
    }

    /// Begins a new title reconciliation run for an untitled session, superseding any prior
    /// in-flight run.
    pub fn begin_replacing_untitled(&mut self) -> Option<TitleGenerationTicket> {
        if self.closed || self.has_emitted_title {
            return None;
        }

        self.abort_active_handles();
        self.epoch = self.epoch.wrapping_add(1);
        self.in_flight = true;

        let (cancel_tx, cancel_rx) = oneshot::channel();
        self.cancel_tx = Some(cancel_tx);

        Some(TitleGenerationTicket {
            epoch: self.epoch,
            cancel_rx,
        })
    }

    /// Attaches a spawned background task handle to `epoch`, aborting immediately if stale.
    pub fn attach_task(&mut self, epoch: u64, handle: JoinHandle<()>) {
        if !self.is_current(epoch) {
            handle.abort();
            return;
        }

        if let Some(prev) = self.task.replace(handle) {
            prev.abort();
        }
    }

    /// Marks the run for `epoch` finished and returns whether its result may still be applied.
    pub fn finish(&mut self, epoch: u64) -> bool {
        if self.epoch == epoch {
            self.in_flight = false;
            self.cancel_tx = None;
            self.task = None;
        }

        self.is_current(epoch)
    }

    /// Records that a live title has already been emitted and cancels any pending fallback run.
    pub fn mark_title_emitted(&mut self) {
        self.has_emitted_title = true;
        self.epoch = self.epoch.wrapping_add(1);
        self.in_flight = false;
        self.abort_active_handles();
    }

    /// Claims one-shot title emission for `epoch` if still valid and untitled.
    pub fn try_claim_title_emission(&mut self, epoch: u64) -> bool {
        if !self.is_current(epoch) || self.has_emitted_title {
            return false;
        }

        self.has_emitted_title = true;
        self.in_flight = false;
        self.cancel_tx = None;
        self.task = None;

        true
    }

    /// Invalidates any in-flight title run so a user-authored rename always wins.
    pub fn cancel(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.in_flight = false;
        self.abort_active_handles();
    }

    /// Resets per-session title state when opening or switching to another session.
    pub fn reset_session(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.in_flight = false;
        self.has_emitted_title = false;
        self.abort_active_handles();
    }

    /// Permanently stops title generation when the owning client closes or disconnects.
    pub fn close(&mut self) {
        self.closed = true;
        self.in_flight = false;
        self.has_emitted_title = false;
        self.epoch = self.epoch.wrapping_add(1);
        self.abort_active_handles();
    }

    fn abort_active_handles(&mut self) {
        if let Some(cancel_tx) = self.cancel_tx.take() {
            let _ = cancel_tx.send(());
        }
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancel_on_rename_invalidates_in_flight_epoch_and_notifies_waiter() {
        let mut coord = TitleGenerationCoordinator::new();
        let mut ticket = coord.try_begin().expect("first run");
        assert!(coord.is_in_flight());
        assert!(coord.try_begin().is_none());

        coord.cancel();
        assert!(!coord.is_in_flight());
        assert!(ticket.cancel_rx.try_recv().is_ok());
        assert!(!coord.is_current(ticket.epoch));
        assert!(!coord.finish(ticket.epoch));
    }

    #[test]
    fn close_permanently_blocks_future_title_runs() {
        let mut coord = TitleGenerationCoordinator::new();
        let ticket = coord.try_begin().expect("first run");
        coord.close();

        assert!(coord.is_closed());
        assert!(!coord.finish(ticket.epoch));
        assert!(coord.try_begin().is_none());
        assert!(coord.begin_replacing_untitled().is_none());
    }

    #[test]
    fn live_title_blocks_fallback_claim_until_session_reset() {
        let mut coord = TitleGenerationCoordinator::new();
        let ticket = coord.begin_replacing_untitled().expect("untitled run");

        coord.mark_title_emitted();
        assert!(coord.has_emitted_title());
        assert!(!coord.try_claim_title_emission(ticket.epoch));
        assert!(coord.begin_replacing_untitled().is_none());

        coord.reset_session();
        assert!(!coord.has_emitted_title());
        let next = coord.begin_replacing_untitled().expect("after reset");
        assert!(coord.try_claim_title_emission(next.epoch));
        assert!(!coord.try_claim_title_emission(next.epoch));
    }

    #[test]
    fn resolves_generated_title_or_provisional_fallback() {
        let fallback = TitleGenerationCoordinator::provisional_title("  Fix login flow  ");
        assert_eq!(fallback.as_deref(), Some("Fix login flow"));

        assert_eq!(
            TitleGenerationCoordinator::resolve_title_or_provisional(
                Some("  Audit Auth  "),
                fallback.clone()
            ),
            Some("Audit Auth".to_string())
        );

        assert_eq!(
            TitleGenerationCoordinator::resolve_title_or_provisional(Some("   "), fallback),
            Some("Fix login flow".to_string())
        );
    }
}
