use std::time::Duration;

use tokio::time::Instant;

use crate::ghostty::ProgressState;

pub const STARTUP_GRACE: Duration = Duration::from_millis(700);
pub const TYPING_ECHO_WINDOW: Duration = Duration::from_millis(220);
pub const RESIZE_SUPPRESS_WINDOW: Duration = Duration::from_millis(350);
pub const OUTPUT_BUSY_MIN_SPAN: Duration = Duration::from_millis(180);
pub const OUTPUT_CONTINUATION_WINDOW: Duration = Duration::from_millis(2000);
pub const OUTPUT_IDLE_TIMEOUT: Duration = Duration::from_millis(1800);

/// Hybrid busy/idle activity tracker combining deterministic signals (OSC 133
/// semantic prompts and OSC 9;4 progress) with a sustained-output heuristic
/// that filters startup banners, typing echo, and resize redraws.
pub struct ActivityTracker {
    created_at: Instant,
    semantic_busy: bool,
    progress_busy: bool,
    output_busy: bool,
    busy: bool,
    pending_change: Option<bool>,
    last_typing_input_at: Option<Instant>,
    last_submit_at: Option<Instant>,
    last_resize_at: Option<Instant>,
    output_burst_start: Option<Instant>,
    last_output_at: Option<Instant>,
    idle_deadline: Option<Instant>,
}

impl ActivityTracker {
    pub fn new(now: Instant) -> Self {
        Self {
            created_at: now,
            semantic_busy: false,
            progress_busy: false,
            output_busy: false,
            busy: false,
            pending_change: None,
            last_typing_input_at: None,
            last_submit_at: None,
            last_resize_at: None,
            output_burst_start: None,
            last_output_at: None,
            idle_deadline: None,
        }
    }

    pub fn is_busy(&self) -> bool {
        self.busy
    }

    pub fn take_busy_change(&mut self) -> Option<bool> {
        self.pending_change.take()
    }

    pub fn idle_deadline(&self) -> Option<Instant> {
        self.output_busy.then_some(self.idle_deadline?)
    }

    pub fn on_input(&mut self, bytes: &[u8], now: Instant) {
        if bytes.is_empty() {
            return;
        }

        if bytes.iter().any(|&b| b == b'\r' || b == b'\n' || b == 0x03) {
            self.last_submit_at = Some(now);
            self.last_typing_input_at = None;

            return;
        }

        self.last_typing_input_at = Some(now);

        if !self.output_busy {
            self.output_burst_start = None;
        }
    }

    pub fn on_resize(&mut self, now: Instant) {
        self.last_resize_at = Some(now);
    }

    pub fn on_semantic_busy(&mut self) {
        self.semantic_busy = true;

        self.sync_busy();
    }

    pub fn on_semantic_idle(&mut self) {
        self.semantic_busy = false;
        self.progress_busy = false;
        self.output_busy = false;
        self.output_burst_start = None;
        self.last_output_at = None;
        self.idle_deadline = None;

        self.sync_busy();
    }

    pub fn on_progress(&mut self, state: ProgressState) {
        match state {
            ProgressState::Set | ProgressState::Indeterminate => self.progress_busy = true,
            ProgressState::Remove | ProgressState::Error | ProgressState::Pause => {
                self.progress_busy = false;
            }
        }

        self.sync_busy();
    }

    pub fn on_output(&mut self, bytes_len: usize, semantic_idle_in_batch: bool, now: Instant) {
        if bytes_len == 0 || semantic_idle_in_batch {
            return;
        }

        let in_startup_grace = self.last_submit_at.is_none()
            && now.saturating_duration_since(self.created_at) < STARTUP_GRACE;

        let in_typing_echo = self
            .last_typing_input_at
            .is_some_and(|at| now.saturating_duration_since(at) <= TYPING_ECHO_WINDOW);

        let in_resize_window = self
            .last_resize_at
            .is_some_and(|at| now.saturating_duration_since(at) <= RESIZE_SUPPRESS_WINDOW);

        if self.output_busy {
            if !in_typing_echo && !in_resize_window {
                self.last_output_at = Some(now);
                self.idle_deadline = Some(now + OUTPUT_IDLE_TIMEOUT);
            }
        } else if !in_startup_grace && !in_typing_echo && !in_resize_window {
            let restart_burst = self.output_burst_start.is_none()
                || self.last_output_at.is_some_and(|at| {
                    now.saturating_duration_since(at) > OUTPUT_CONTINUATION_WINDOW
                });

            if restart_burst {
                self.output_burst_start = Some(now);
            }

            self.last_output_at = Some(now);

            if let Some(burst_start) = self.output_burst_start
                && now.saturating_duration_since(burst_start) >= OUTPUT_BUSY_MIN_SPAN
            {
                self.output_busy = true;
                self.idle_deadline = Some(now + OUTPUT_IDLE_TIMEOUT);
            }
        }

        self.sync_busy();
    }

    pub fn on_tick(&mut self, now: Instant) {
        if !self.output_busy {
            return;
        }

        if self.idle_deadline.is_some_and(|deadline| now >= deadline) {
            self.output_busy = false;
            self.output_burst_start = None;
            self.idle_deadline = None;

            self.sync_busy();
        }
    }

    pub fn on_exit(&mut self) {
        self.semantic_busy = false;
        self.progress_busy = false;
        self.output_busy = false;
        self.output_burst_start = None;
        self.last_output_at = None;
        self.idle_deadline = None;

        self.sync_busy();
    }

    fn sync_busy(&mut self) {
        let next = self.semantic_busy || self.progress_busy || self.output_busy;

        if next != self.busy {
            self.busy = next;
            self.pending_change = Some(next);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic_osc133_and_progress_signals_override_heuristic() {
        let t0 = Instant::now();

        let mut tracker = ActivityTracker::new(t0);

        tracker.on_semantic_busy();

        assert!(tracker.is_busy());
        assert_eq!(tracker.take_busy_change(), Some(true));

        tracker.on_semantic_idle();

        assert!(!tracker.is_busy());
        assert_eq!(tracker.take_busy_change(), Some(false));

        tracker.on_progress(ProgressState::Indeterminate);

        assert!(tracker.is_busy());

        tracker.on_progress(ProgressState::Remove);

        assert!(!tracker.is_busy());
    }

    #[test]
    fn heuristic_filters_startup_echo_and_resize_and_expires_after_idle_timeout() {
        let t0 = Instant::now();

        let mut tracker = ActivityTracker::new(t0);

        // Startup banner within 700ms grace stays idle.
        tracker.on_output(64, false, t0 + Duration::from_millis(100));
        tracker.on_output(64, false, t0 + Duration::from_millis(400));

        assert!(!tracker.is_busy());

        // Typing echo stays idle.
        let t_type = t0 + Duration::from_millis(900);

        tracker.on_input(b"a", t_type);
        tracker.on_output(1, false, t_type + Duration::from_millis(50));
        tracker.on_output(1, false, t_type + Duration::from_millis(200));

        assert!(!tracker.is_busy());

        // Resize redraw stays idle.
        let t_resize = t0 + Duration::from_millis(1500);

        tracker.on_resize(t_resize);
        tracker.on_output(200, false, t_resize + Duration::from_millis(100));
        tracker.on_output(200, false, t_resize + Duration::from_millis(300));

        assert!(!tracker.is_busy());

        // Sustained output past 180ms marks busy, then returns idle after 1800ms quiet.
        let t_run = t0 + Duration::from_millis(2500);

        tracker.on_input(b"\r", t_run);
        tracker.on_output(100, false, t_run + Duration::from_millis(10));

        assert!(!tracker.is_busy());

        tracker.on_output(100, false, t_run + Duration::from_millis(200));

        assert!(tracker.is_busy());

        let deadline = tracker.idle_deadline().unwrap();

        tracker.on_tick(deadline);

        assert!(!tracker.is_busy());
    }
}
