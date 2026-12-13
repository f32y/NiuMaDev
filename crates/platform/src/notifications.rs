//! OS-native desktop notification delivery, identity registration, and click activation channel.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::OnceLock;

use parking_lot::Mutex;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

const MAX_WINDOWS_TAG_LEN: usize = 64;

/// Application notification identity (`AUMID` on Windows, `appname` on Unix).
pub const APP_NOTIFICATION_IDENTITY: &str = "NiuMaDev";

/// OS-level desktop notification payload ready for platform delivery.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OsNotification {
    pub title: String,
    pub body: String,
    pub tag: Option<String>,
    pub activation_id: Option<String>,
}

fn activation_sender_slot() -> &'static Mutex<Option<UnboundedSender<Option<String>>>> {
    static SLOT: OnceLock<Mutex<Option<UnboundedSender<Option<String>>>>> = OnceLock::new();

    SLOT.get_or_init(|| Mutex::new(None))
}

/// Registers the latest subscriber for OS notification click activations.
pub fn subscribe_notification_activations() -> UnboundedReceiver<Option<String>> {
    let (sender, receiver) = unbounded_channel();

    *activation_sender_slot().lock() = Some(sender);

    receiver
}

/// Emits a notification click activation to the active subscriber (if any).
pub fn emit_notification_activation(activation_id: Option<String>) {
    let mut slot = activation_sender_slot().lock();

    if let Some(sender) = slot.as_ref()
        && sender.send(activation_id).is_err()
    {
        *slot = None;
    }
}

/// Registers the process notification identity before any GUI window is created.
pub fn init_os_notifications() {
    #[cfg(windows)]
    crate::windows::notifications::init_process_aumid();
}

/// Synchronizes persistent OS notification metadata (such as the Windows Start Menu shortcut).
///
/// Intended to be invoked off the UI thread after startup.
pub fn ensure_os_notification_identity() {
    #[cfg(windows)]
    crate::windows::notifications::ensure_identity_once();
}

/// Submits a native OS notification for delivery.
///
/// On Windows this enqueues onto the dedicated COM MTA worker; on desktop Unix it delivers
/// synchronously on the calling thread (callers should invoke from a background executor).
pub fn deliver_os_notification(notification: OsNotification) {
    #[cfg(windows)]
    crate::windows::notifications::submit_show(notification);

    #[cfg(all(unix, not(any(target_os = "ios", target_os = "android"))))]
    crate::unix::notifications::deliver_notification(&notification);

    #[cfg(not(any(windows, all(unix, not(any(target_os = "ios", target_os = "android"))))))]
    let _ = notification;
}

/// Dismisses any previously posted OS notification matching `tag`.
pub fn dismiss_os_notification(_tag: String) {
    #[cfg(windows)]
    crate::windows::notifications::submit_dismiss(_tag);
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
pub fn build_windows_toast_xml(title: &str, body: &str) -> String {
    let effective_title = if title.is_empty() {
        APP_NOTIFICATION_IDENTITY
    } else {
        title
    };

    format!(
        r#"<toast><visual><binding template="ToastGeneric"><text>{}</text><text>{}</text></binding></visual></toast>"#,
        escape_xml(effective_title, false),
        escape_xml(body, false),
    )
}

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
        build_windows_toast_xml, emit_notification_activation, normalize_toast_tag,
        subscribe_notification_activations,
    };

    #[test]
    fn windows_toast_xml_escapes_text_and_falls_back_to_app_identity() {
        let xml = build_windows_toast_xml("A < B & C", "say > \"yes\"");

        assert!(xml.contains("A &lt; B &amp; C"));
        assert!(xml.contains("say &gt; \"yes\""));
        assert!(!xml.contains("silent=\"true\""));

        let fallback = build_windows_toast_xml("", "");

        assert!(fallback.contains("<text>NiuMaDev</text>"));
    }

    #[test]
    fn normalize_toast_tag_preserves_short_ids_and_hashes_oversized_tags() {
        assert_eq!(normalize_toast_tag("chat-123_abc"), "chat-123_abc");
        assert_eq!(normalize_toast_tag("   "), "");

        let long = "a".repeat(80);
        let normalized = normalize_toast_tag(&long);

        assert_eq!(normalized.len(), 16);
        assert_ne!(normalized, long);
        assert_eq!(normalized, normalize_toast_tag(&long));
    }

    #[test]
    fn activation_channel_routes_clicks_to_latest_subscriber() {
        let mut rx = subscribe_notification_activations();

        emit_notification_activation(Some("chat-toast-click".to_string()));

        assert_eq!(
            rx.try_recv().ok(),
            Some(Some("chat-toast-click".to_string()))
        );

        let mut replacement_rx = subscribe_notification_activations();

        emit_notification_activation(None);

        assert_eq!(replacement_rx.try_recv().ok(), Some(None));
    }
}
