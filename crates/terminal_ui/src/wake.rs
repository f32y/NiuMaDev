use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};

const STATE_IDLE: u8 = 0;
const STATE_QUEUED: u8 = 1;
const STATE_QUEUED_RESIGNAL: u8 = 2;

/// Classification of wakeups sent from the `Termio` actor to the GPUI pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WakeKind {
    /// Viewport frame damage; coalesced while a prior wakeup is pending.
    Content,
}

pub type WakeReceiver = UnboundedReceiver<WakeKind>;

/// Lock-free 3-state coalescing signal bridging `Termio` and a GPUI foreground task.
#[derive(Clone)]
pub struct WakeSignal {
    state: Arc<AtomicU8>,
    tx: UnboundedSender<WakeKind>,
}

pub fn wake_channel() -> (WakeSignal, WakeReceiver) {
    let (tx, rx) = unbounded();

    (
        WakeSignal {
            state: Arc::new(AtomicU8::new(STATE_IDLE)),
            tx,
        },
        rx,
    )
}

impl WakeSignal {
    pub fn signal(&self, kind: WakeKind) -> bool {
        let prev = self
            .state
            .try_update(
                Ordering::SeqCst,
                Ordering::Acquire,
                |current| match current {
                    STATE_IDLE => Some(STATE_QUEUED),
                    STATE_QUEUED | STATE_QUEUED_RESIGNAL => Some(STATE_QUEUED_RESIGNAL),
                    _ => Some(STATE_QUEUED_RESIGNAL),
                },
            )
            .expect("state transition always returns Some");

        if prev == STATE_IDLE {
            let _ = self.tx.unbounded_send(kind);

            true
        } else {
            false
        }
    }

    /// Resets the coalescing state to `IDLE` right before the UI reads `latest_frame()`.
    /// Any PTY frame published after this point observes `IDLE` and schedules a fresh wakeup,
    /// while burst frames published before this point are already covered by `latest_frame()`.
    pub fn ack_before_read(&self) {
        self.state.store(STATE_IDLE, Ordering::SeqCst);
    }

    pub fn mark_delivered(&self) {
        let prev = self
            .state
            .try_update(
                Ordering::AcqRel,
                Ordering::Acquire,
                |current| match current {
                    STATE_QUEUED => Some(STATE_IDLE),
                    STATE_QUEUED_RESIGNAL => Some(STATE_QUEUED),
                    _ => Some(STATE_IDLE),
                },
            )
            .expect("state transition always returns Some");

        if prev == STATE_QUEUED_RESIGNAL {
            let _ = self.tx.unbounded_send(WakeKind::Content);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalesces_burst_content_wakes_and_resignals_after_delivery() {
        let (signal, mut rx) = wake_channel();

        assert!(signal.signal(WakeKind::Content));
        assert!(!signal.signal(WakeKind::Content));
        assert!(!signal.signal(WakeKind::Content));

        assert_eq!(rx.try_recv().ok(), Some(WakeKind::Content));
        assert!(rx.try_recv().is_err());

        signal.mark_delivered();

        assert_eq!(rx.try_recv().ok(), Some(WakeKind::Content));
        assert!(rx.try_recv().is_err());

        // Delivering the re-signaled wakeup returns to IDLE cleanly.
        signal.mark_delivered();

        assert!(rx.try_recv().is_err());
        assert!(signal.signal(WakeKind::Content));
        assert_eq!(rx.try_recv().ok(), Some(WakeKind::Content));
    }
}
