use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};

/// Classification of wakeups sent from the `Termio` actor to the GPUI pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WakeKind {
    /// Viewport frame damage; coalesced while a prior wakeup is pending.
    Content,
    /// Host metadata/lifecycle events; bypasses coalescing so hidden tabs still update.
    HostEvents,
}

pub type WakeReceiver = UnboundedReceiver<WakeKind>;

/// Lock-free 2-flag coalescing signal bridging `Termio` and a GPUI foreground task.
#[derive(Clone)]
pub struct WakeSignal {
    queued: Arc<AtomicBool>,
    resignal: Arc<AtomicBool>,
    tx: UnboundedSender<WakeKind>,
}

pub fn wake_channel() -> (WakeSignal, WakeReceiver) {
    let (tx, rx) = unbounded();

    (
        WakeSignal {
            queued: Arc::new(AtomicBool::new(false)),
            resignal: Arc::new(AtomicBool::new(false)),
            tx,
        },
        rx,
    )
}

impl WakeSignal {
    pub fn signal(&self, kind: WakeKind) -> bool {
        if kind == WakeKind::HostEvents {
            let _ = self.tx.unbounded_send(kind);

            return true;
        }

        if self.queued.swap(true, Ordering::AcqRel) {
            self.resignal.store(true, Ordering::Release);

            return false;
        }

        let _ = self.tx.unbounded_send(kind);

        true
    }

    pub fn mark_delivered(&self) {
        self.queued.store(false, Ordering::Release);

        if self.resignal.swap(false, Ordering::AcqRel) {
            self.signal(WakeKind::Content);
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
    }

    #[test]
    fn host_events_bypass_content_coalescing() {
        let (signal, mut rx) = wake_channel();

        assert!(signal.signal(WakeKind::Content));
        assert!(signal.signal(WakeKind::HostEvents));

        assert_eq!(rx.try_recv().ok(), Some(WakeKind::Content));
        assert_eq!(rx.try_recv().ok(), Some(WakeKind::HostEvents));
    }
}
