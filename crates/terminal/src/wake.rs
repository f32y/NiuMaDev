use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};

pub type WakeReceiver = UnboundedReceiver<()>;

/// Lock-free coalescing signal bridging `Termio` and a GPUI foreground task.
#[derive(Clone)]
pub struct WakeSignal {
    pending: Arc<AtomicBool>,
    tx: UnboundedSender<()>,
}

pub fn wake_channel() -> (WakeSignal, WakeReceiver) {
    let (tx, rx) = unbounded();

    (
        WakeSignal {
            pending: Arc::new(AtomicBool::new(false)),
            tx,
        },
        rx,
    )
}

impl WakeSignal {
    /// Signals that fresh frame content is available; coalesces bursts while a prior signal is pending.
    pub fn signal(&self) -> bool {
        if !self.pending.swap(true, Ordering::AcqRel) {
            let _ = self.tx.unbounded_send(());

            true
        } else {
            false
        }
    }

    /// Resets the coalescing flag right before the UI reads `latest_frame()`.
    /// Any PTY frame published after this point observes `false` and schedules a fresh wakeup,
    /// while burst frames published before this point are already covered by `latest_frame()`.
    pub fn ack_before_read(&self) {
        self.pending.store(false, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalesces_burst_content_wakes_and_resignals_after_ack() {
        let (signal, mut rx) = wake_channel();

        assert!(signal.signal());
        assert!(!signal.signal());
        assert!(!signal.signal());

        assert_eq!(rx.try_recv().ok(), Some(()));
        assert!(rx.try_recv().is_err());

        signal.ack_before_read();

        assert!(signal.signal());
        assert_eq!(rx.try_recv().ok(), Some(()));
        assert!(rx.try_recv().is_err());
    }
}
