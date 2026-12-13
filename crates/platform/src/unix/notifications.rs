//! Desktop Unix (macOS / Linux) native notification delivery via `notify-rust`.

use crate::notifications::{OsNotification, active_notification_identity};

pub(crate) fn deliver_notification(notification: &OsNotification) {
    let identity = active_notification_identity();

    if let Err(err) = notify_rust::Notification::new()
        .appname(identity.app_id)
        .summary(&notification.title)
        .body(&notification.body)
        .show()
    {
        tracing::debug!(error = %err, "desktop notification delivery skipped");
    }
}
