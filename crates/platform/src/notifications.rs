//! OS-native desktop notification delivery, identity registration, and click activation channel.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::OnceLock;

use parking_lot::Mutex;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

#[cfg(all(unix, not(any(target_os = "ios", target_os = "android"))))]
use crate::unix::notifications as unix_notifications;
#[cfg(windows)]
use crate::windows::notifications as windows_notifications;

const MAX_WINDOWS_TAG_LEN: usize = 64;

const DEFAULT_NOTIFICATION_IDENTITY: NotificationIdentity = NotificationIdentity {
    app_id: "Application",
    shortcut_file_name: "Application.lnk",
};

/// Application identity used when registering and delivering OS notifications.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NotificationIdentity {
    /// Windows `AppUserModelID` and Unix desktop `appname`.
    pub app_id: &'static str,
    /// Windows Start Menu shortcut file name (e.g. `"MyApp.lnk"`).
    pub shortcut_file_name: &'static str,
}

static NOTIFICATION_IDENTITY: OnceLock<NotificationIdentity> = OnceLock::new();

pub(crate) fn active_notification_identity() -> NotificationIdentity {
    NOTIFICATION_IDENTITY
        .get()
        .copied()
        .unwrap_or(DEFAULT_NOTIFICATION_IDENTITY)
}

/// OS-level desktop notification payload ready for platform delivery.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OsNotification {
    pub title: String,
    pub body: String,
    pub tag: Option<String>,
    pub activation_id: Option<String>,
}

/// Payload delivered when the user clicks an OS desktop notification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotificationActivation {
    pub activation_id: Option<String>,
}

/// Opaque receiver yielding notification click activation payloads without exposing `tokio`
/// channel types in `nmd_platform`'s public API.
pub struct NotificationActivationReceiver {
    rx: UnboundedReceiver<NotificationActivation>,
}

impl NotificationActivationReceiver {
    /// Waits for the next OS notification click activation, returning `None` once superseded or
    /// closed.
    pub async fn recv(&mut self) -> Option<NotificationActivation> {
        self.rx.recv().await
    }

    #[cfg(test)]
    pub(crate) fn try_recv(&mut self) -> Option<NotificationActivation> {
        self.rx.try_recv().ok()
    }
}

static ACTIVATION_SLOT: Mutex<Option<UnboundedSender<NotificationActivation>>> = Mutex::new(None);

/// Registers the latest subscriber for OS notification click activations.
pub fn subscribe_notification_activations() -> NotificationActivationReceiver {
    let (sender, rx) = unbounded_channel();

    *ACTIVATION_SLOT.lock() = Some(sender);

    NotificationActivationReceiver { rx }
}

/// Emits a notification click activation to the active subscriber (if any).
pub fn emit_notification_activation(activation_id: Option<String>) {
    let mut slot = ACTIVATION_SLOT.lock();

    if let Some(sender) = slot.as_ref()
        && sender
            .send(NotificationActivation { activation_id })
            .is_err()
    {
        *slot = None;
    }
}

/// Registers the process notification identity before any GUI window is created.
pub fn init_os_notifications(identity: NotificationIdentity) {
    let _ = NOTIFICATION_IDENTITY.set(identity);

    #[cfg(windows)]
    windows_notifications::init_process_aumid();
}

/// Synchronizes persistent OS notification metadata (such as the Windows Start Menu shortcut).
///
/// Intended to be invoked off the UI thread after startup.
pub fn ensure_os_notification_identity() {
    #[cfg(windows)]
    windows_notifications::ensure_identity_once();
}

/// Submits a native OS notification for delivery.
///
/// On Windows this enqueues onto the dedicated COM MTA worker; on desktop Unix it delivers
/// synchronously on the calling thread (callers should invoke from a background executor).
pub fn deliver_os_notification(notification: OsNotification) {
    #[cfg(windows)]
    windows_notifications::submit_show(notification);

    #[cfg(all(unix, not(any(target_os = "ios", target_os = "android"))))]
    unix_notifications::deliver_notification(&notification);

    #[cfg(not(any(windows, all(unix, not(any(target_os = "ios", target_os = "android"))))))]
    let _ = notification;
}

/// Dismisses any previously posted OS notification matching `tag`.
pub fn dismiss_os_notification(_tag: String) {
    #[cfg(windows)]
    windows_notifications::submit_dismiss(_tag);
}

/// Normalizes a notification tag to fit Windows' 64-character Toast tag limit.
pub fn normalize_toast_tag(raw: &str) -> String {
    let trimmed = raw.trim();

    if trimmed.is_empty() {
        return String::new();
    }

    if trimmed.len() <= MAX_WINDOWS_TAG_LEN
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
    {
        return trimmed.to_string();
    }

    let mut hasher = DefaultHasher::new();

    trimmed.hash(&mut hasher);

    format!("{:016x}", hasher.finish())
}

/// Builds a `ToastGeneric` XML document for native Windows Toast notifications.
#[cfg(any(windows, test))]
pub(crate) fn build_windows_toast_xml(app_id: &str, title: &str, body: &str) -> String {
    let effective_title = if title.is_empty() { app_id } else { title };

    format!(
        r#"<toast><visual><binding template="ToastGeneric"><text>{}</text><text>{}</text></binding></visual></toast>"#,
        escape_xml(effective_title, false),
        escape_xml(body, false),
    )
}

#[cfg(any(windows, test))]
fn escape_xml(value: &str, attribute: bool) -> String {
    let mut escaped = String::with_capacity(value.len());

    for ch in value.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' if attribute => escaped.push_str("&quot;"),
            '\'' if attribute => escaped.push_str("&apos;"),
            _ => escaped.push(ch),
        }
    }

    escaped
}

#[cfg(test)]
mod tests {
    use super::{
        NotificationActivation, build_windows_toast_xml, emit_notification_activation,
        normalize_toast_tag, subscribe_notification_activations,
    };

    #[test]
    fn windows_toast_xml_escapes_text_and_falls_back_to_app_identity() {
        let xml = build_windows_toast_xml("DemoApp", "A < B & C", "say > \"yes\"");

        assert!(xml.contains("A &lt; B &amp; C"));
        assert!(xml.contains("say &gt; \"yes\""));
        assert!(!xml.contains("silent=\"true\""));

        let fallback = build_windows_toast_xml("DemoApp", "", "");

        assert!(fallback.contains("<text>DemoApp</text>"));
    }

    #[test]
    fn normalize_toast_tag_preserves_short_ids_and_hashes_oversized_tags() {
        assert_eq!(normalize_toast_tag("chat-123_abc"), "chat-123_abc");
        assert_eq!(normalize_toast_tag("   "), "");

        let long = "a".repeat(80);
        let hashed = normalize_toast_tag(&long);

        assert_eq!(hashed.len(), 16);
        assert_eq!(hashed, normalize_toast_tag(&long));
    }

    #[test]
    fn activation_channel_routes_clicks_to_latest_subscriber() {
        let mut rx = subscribe_notification_activations();

        emit_notification_activation(Some("chat-1".to_string()));
        emit_notification_activation(None);

        assert_eq!(
            rx.try_recv(),
            Some(NotificationActivation {
                activation_id: Some("chat-1".to_string()),
            })
        );
        assert_eq!(
            rx.try_recv(),
            Some(NotificationActivation {
                activation_id: None,
            })
        );

        let mut replacement_rx = subscribe_notification_activations();

        emit_notification_activation(Some("chat-2".to_string()));

        assert_eq!(
            replacement_rx.try_recv(),
            Some(NotificationActivation {
                activation_id: Some("chat-2".to_string()),
            })
        );
    }
}
