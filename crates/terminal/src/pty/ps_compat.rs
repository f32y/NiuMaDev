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
