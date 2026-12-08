use std::time::Duration;

use tokio::time::Instant;

pub const RESIZE_INPUT_DELAY: Duration = Duration::from_millis(80);
pub const MAX_QUEUED_INPUT_DELAY: Duration = Duration::from_millis(250);

/// Holds queued keystrokes briefly after a ConPTY resize so PowerShell and
/// PSReadLine finish processing the resize before reading new input.
#[derive(Default, Debug)]
pub struct PowerShellCompatibility {
    enabled: bool,
    resize_deadline: Option<Instant>,
}

impl PowerShellCompatibility {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            resize_deadline: None,
        }
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;

        if !enabled {
            self.resize_deadline = None;
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn resized(&mut self, now: Instant) {
        self.resize_deadline = self.enabled.then_some(now + RESIZE_INPUT_DELAY);
    }

    pub fn clear_resize(&mut self) {
        self.resize_deadline = None;
    }

    pub fn input_limit(&self, now: Instant) -> Option<Instant> {
        self.enabled.then_some(now + MAX_QUEUED_INPUT_DELAY)
    }

    /// Bounded deadline for the front queued input. Returns the earlier of the
    /// active resize pause and the input's own cap so rapid resize bursts do
    /// not starve older keystrokes indefinitely.
    pub fn deadline(&self, input_limit: Option<Instant>) -> Option<Instant> {
        Some(self.resize_deadline?.min(input_limit?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_compatibility_never_delays_input() {
        let mut compat = PowerShellCompatibility::new(false);

        let now = Instant::now();

        compat.resized(now);

        assert_eq!(compat.input_limit(now), None);
        assert_eq!(compat.deadline(compat.input_limit(now)), None);
    }

    #[test]
    fn enabled_compatibility_delays_80ms_and_caps_at_250ms() {
        let mut compat = PowerShellCompatibility::new(true);

        let t0 = Instant::now();
        let input_limit = compat.input_limit(t0);

        compat.resized(t0);

        assert_eq!(compat.deadline(input_limit), Some(t0 + RESIZE_INPUT_DELAY));

        // Repeated resizes push the 80ms window forward, bounded by the 250ms cap.
        let t_late = t0 + Duration::from_millis(220);

        compat.resized(t_late);

        assert_eq!(
            compat.deadline(input_limit),
            Some(t0 + MAX_QUEUED_INPUT_DELAY)
        );

        compat.clear_resize();

        assert_eq!(compat.deadline(input_limit), None);
    }
}
