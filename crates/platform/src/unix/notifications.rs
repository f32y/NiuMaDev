//! Desktop Unix (macOS / Linux) native notification delivery via `notify-rust`.

use crate::notifications::{APP_NOTIFICATION_IDENTITY, OsNotification};

pub(crate) fn deliver_notification(notification: &OsNotification) {
    if let Err(err) = notify_rust::Notification::new()
        .appname(APP_NOTIFICATION_IDENTITY)
        .summary(&notification.title)
        .body(&notification.body)
        .show()
    {
        tracing::debug!(error = %err, "desktop notification delivery skipped");
    }
}
