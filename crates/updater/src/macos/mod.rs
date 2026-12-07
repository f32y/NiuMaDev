//! Sparkle lifecycle and application update settings on macOS.
//!
//! Sparkle presents its own AppKit progress dialogs, verifies EdDSA signatures, handles `.dmg`
//! extraction and bundle replacement, and sends a standard quit event before installing so the
//! host's normal shutdown handlers run automatically.

pub use crate::macos::sparkle::StartError;

mod sparkle;

use nmt_protocol::state::UpdateChannel;

use crate::macos::sparkle::{Channel, Updater as SparkleUpdater};

/// Running Sparkle updater kept alive on the main thread for the lifetime of the app.
pub struct Updater(SparkleUpdater);

impl Updater {
    /// Starts Sparkle unless `testing` is true. Unpackaged development builds report
    /// `StartError::NoFeedConfigured` cleanly instead of displaying an error alert.
    pub fn start(
        auto_check: bool,
        channel: UpdateChannel,
        testing: bool,
    ) -> Result<Option<Self>, StartError> {
        if testing {
            return Ok(None);
        }

        let updater = SparkleUpdater::start(to_sparkle_channel(channel))?;

        updater.set_automatic_checks(auto_check);

        Ok(Some(Self(updater)))
    }

    pub fn set_settings(&self, auto_check: bool, channel: UpdateChannel) {
        self.0.set_automatic_checks(auto_check);
        self.0.set_channel(to_sparkle_channel(channel));
    }

    /// Triggers a user-initiated update check using Sparkle's native UI.
    pub fn check(&self) -> bool {
        if !self.can_check() {
            return false;
        }

        self.0.check_for_updates();

        true
    }

    pub fn can_check(&self) -> bool {
        self.0.can_check_for_updates()
    }
}

fn to_sparkle_channel(channel: UpdateChannel) -> Channel {
    match channel {
        UpdateChannel::Stable => Channel::Stable,
        UpdateChannel::Nightly => Channel::Nightly,
    }
}
