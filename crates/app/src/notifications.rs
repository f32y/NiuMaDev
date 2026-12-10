//! Native OS desktop notification evaluation, identity registration, and background delivery.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, OnceLock};

use nmd_protocol::chat::ChatPhase;
use nmd_protocol::id::ChatId;
use parking_lot::Mutex;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

const MAX_TITLE_CHARS: usize = 120;
const MAX_BODY_CHARS: usize = 300;
const MAX_WINDOWS_TAG_LEN: usize = 64;

pub const APP_NOTIFICATION_IDENTITY: &str = "NiuMaDev";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DesktopNotificationKind {
    TurnComplete,
    ApprovalNeeded,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DesktopNotification {
    pub kind: DesktopNotificationKind,
    pub chat_id: Option<ChatId>,
    pub title: String,
    pub body: String,
}

pub type DesktopNotificationSink = Arc<dyn Fn(DesktopNotification) + Send + Sync>;

#[derive(Clone, Copy, Debug)]
pub struct PhaseNotificationInput {
    pub prev_phase: ChatPhase,
    pub next_phase: ChatPhase,
    pub is_foreground_chat: bool,
    pub notify_on_turn_complete: bool,
    pub notify_on_approval: bool,
}

fn activation_sender_slot() -> &'static Mutex<Option<UnboundedSender<Option<ChatId>>>> {
    static SENDER: OnceLock<Mutex<Option<UnboundedSender<Option<ChatId>>>>> = OnceLock::new();

    SENDER.get_or_init(|| Mutex::new(None))
}

/// Registers the foreground receiver for OS notification click activations so clicking a toast
/// raises the main window and selects the target chat.
pub fn subscribe_notification_activations() -> UnboundedReceiver<Option<ChatId>> {
    let (sender, receiver) = unbounded_channel();

    *activation_sender_slot().lock() = Some(sender);

    receiver
}

#[cfg_attr(not(windows), allow(dead_code))]
fn emit_notification_activation(chat_id: Option<ChatId>) {
    if let Some(sender) = activation_sender_slot().lock().as_ref() {
        let _ = sender.send(chat_id);
    }
}

/// Decides whether a conversation status transition should emit a native desktop notification.
pub fn evaluate_phase_notification(
    input: PhaseNotificationInput,
) -> Option<DesktopNotificationKind> {
    if input.prev_phase == input.next_phase || input.is_foreground_chat {
        return None;
    }

    if input.next_phase == ChatPhase::AwaitingPermission && input.notify_on_approval {
        return Some(DesktopNotificationKind::ApprovalNeeded);
    }

    let finished_active_turn = matches!(
        input.prev_phase,
        ChatPhase::Prompting | ChatPhase::AwaitingPermission
    ) && input.next_phase == ChatPhase::Ready;

    if finished_active_turn && input.notify_on_turn_complete {
        return Some(DesktopNotificationKind::TurnComplete);
    }

    None
}

/// Sanitizes and truncates title/body for OS delivery; returns `None` if title is blank.
pub fn format_notification_payload(notification: &DesktopNotification) -> Option<(String, String)> {
    let title = truncate_chars(notification.title.trim(), MAX_TITLE_CHARS);

    if title.is_empty() {
        return None;
    }

    let body = truncate_chars(notification.body.trim(), MAX_BODY_CHARS);

    Some((title, body))
}

/// Registers the OS notification identity during desktop startup so Windows displays `NiuMaDev`
/// and its embedded icon before the first toast is posted.
pub fn init_os_notifications() {
    #[cfg(windows)]
    windows_native::init_startup_identity();
}

/// Enqueues a native OS notification on the ordered background delivery worker.
pub fn submit_os_notification(notification: DesktopNotification) {
    #[cfg(windows)]
    windows_native::submit_show(notification);

    #[cfg(not(windows))]
    {
        use std::thread;

        let _ = thread::Builder::new()
            .name("nmd-notify".to_string())
            .spawn(move || deliver_os_notification(&notification));
    }
}

/// Dismisses any active OS notification previously posted for `chat_id`.
pub fn dismiss_os_notification(chat_id: &ChatId) {
    #[cfg(windows)]
    windows_native::submit_dismiss(chat_id.as_str().to_string());

    #[cfg(not(windows))]
    let _ = chat_id;
}

/// Delivers a native OS notification directly on the calling thread.
pub fn deliver_os_notification(notification: &DesktopNotification) {
    let Some((title, body)) = format_notification_payload(notification) else {
        return;
    };

    #[cfg(windows)]
    {
        let tag = notification
            .chat_id
            .as_ref()
            .map(|id| id.as_str().to_string())
            .unwrap_or_default();

        if let Err(err) = windows_native::show_direct(
            &title,
            &body,
            &tag,
            APP_NOTIFICATION_IDENTITY,
            notification.chat_id.clone(),
        ) {
            tracing::debug!(error = %err, "windows toast notification delivery skipped");
        }
    }

    #[cfg(not(windows))]
    {
        if let Err(err) = notify_rust::Notification::new()
            .appname(APP_NOTIFICATION_IDENTITY)
            .summary(&title)
            .body(&body)
            .show()
        {
            tracing::debug!(error = %err, "desktop notification delivery skipped");
        }
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }

    let mut out: String = text.chars().take(max_chars.saturating_sub(1)).collect();

    out.push('…');

    out
}

/// Normalizes a notification tag to fit Windows' 64-character Toast tag limit.
#[cfg_attr(not(windows), allow(dead_code))]
fn normalize_toast_tag(raw: &str) -> String {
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

/// Builds a `ToastGeneric` XML document matching the v1 native Windows notification payload.
#[cfg_attr(not(windows), allow(dead_code))]
fn build_windows_toast_xml(title: &str, body: &str) -> String {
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

#[cfg_attr(not(windows), allow(dead_code))]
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

#[cfg(windows)]
mod windows_native {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::mpsc::{Sender, channel};
    use std::sync::{Once, OnceLock};
    use std::{env, fs, ptr, thread};

    use nmd_protocol::id::ChatId;
    use windows::Data::Xml::Dom::XmlDocument;
    use windows::Foundation::TypedEventHandler;
    use windows::UI::Notifications::{ToastNotification, ToastNotificationManager, ToastNotifier};
    use windows::Win32::Foundation::{PROPERTYKEY, RPC_E_CHANGED_MODE};
    use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED, CoCreateInstance,
        CoInitializeEx, CoUninitialize, IPersistFile, STGM_READ,
    };
    use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
    use windows::Win32::UI::Shell::{
        IShellLinkW, SetCurrentProcessExplicitAppUserModelID, ShellLink,
    };
    use windows::core::{Error as WindowsError, GUID, HSTRING, IInspectable, Interface};

    use super::{
        APP_NOTIFICATION_IDENTITY, DesktopNotification, build_windows_toast_xml,
        emit_notification_activation, format_notification_payload, normalize_toast_tag,
    };

    const SHORTCUT_FILE_NAME: &str = "NiuMaDev.lnk";

    const APP_ID_KEY: PROPERTYKEY = PROPERTYKEY {
        fmtid: GUID::from_u128(0x9f4c2855_9f79_4b39_a8d0_e1d42de1d5f3),
        pid: 5,
    };

    enum WorkerCommand {
        Show {
            title: String,
            body: String,
            tag: String,
            group: String,
            chat_id: Option<ChatId>,
        },
        Dismiss {
            tag: String,
            group: String,
        },
    }

    struct WorkerState {
        notifier: Option<ToastNotifier>,
        // Retain active ToastNotification instances so in-process Activated COM callbacks
        // stay registered until the toast is replaced or dismissed.
        active_toasts: HashMap<(String, String), ToastNotification>,
    }

    impl WorkerState {
        fn new() -> Self {
            Self {
                notifier: None,
                active_toasts: HashMap::new(),
            }
        }

        fn ensure_notifier(&mut self) -> Result<ToastNotifier, String> {
            if let Some(notifier) = &self.notifier {
                return Ok(notifier.clone());
            }

            ensure_identity_once();
            set_process_aumid()?;

            let app_id: HSTRING = APP_NOTIFICATION_IDENTITY.into();

            let notifier = ToastNotificationManager::CreateToastNotifierWithId(&app_id)
                .map_err(|error| error.to_string())?;

            self.notifier = Some(notifier.clone());

            Ok(notifier)
        }

        fn show(
            &mut self,
            title: &str,
            body: &str,
            raw_tag: &str,
            group: &str,
            chat_id: Option<ChatId>,
        ) -> Result<(), String> {
            let toast = create_toast(title, body, raw_tag, group, chat_id)?;
            let tag = normalize_toast_tag(raw_tag);
            let key = (group.to_string(), tag);

            let notifier = self.ensure_notifier()?;

            if let Some(previous) = self.active_toasts.remove(&key) {
                let _ = notifier.Hide(&previous);
            }

            notifier.Show(&toast).map_err(|error| error.to_string())?;

            self.active_toasts.insert(key, toast);

            Ok(())
        }

        fn dismiss(&mut self, raw_tag: &str, group: &str) -> Result<(), String> {
            let tag = normalize_toast_tag(raw_tag);

            if tag.is_empty() {
                return Ok(());
            }

            let key = (group.to_string(), tag.clone());

            if let Some(previous) = self.active_toasts.remove(&key)
                && let Some(notifier) = &self.notifier
            {
                let _ = notifier.Hide(&previous);
            }

            ToastNotificationManager::History()
                .and_then(|history| {
                    history.RemoveGroupedTagWithId(
                        &tag.into(),
                        &group.into(),
                        &APP_NOTIFICATION_IDENTITY.into(),
                    )
                })
                .map_err(|error| error.to_string())
        }
    }

    pub(super) fn init_startup_identity() {
        if let Err(err) = set_process_aumid() {
            tracing::debug!(error = %err, "failed to set Windows AppUserModelID");
        }

        // Index the Start Menu shortcut off the UI thread so Explorer resolves the app name and
        // icon before the first notification arrives.
        let _ = thread::Builder::new()
            .name("nmd-notify-init".to_string())
            .spawn(|| {
                ensure_identity_once();
            });
    }

    pub(super) fn submit_show(notification: DesktopNotification) {
        let Some((title, body)) = format_notification_payload(&notification) else {
            return;
        };

        let tag = notification
            .chat_id
            .as_ref()
            .map(|id| id.as_str().to_string())
            .unwrap_or_default();

        let _ = worker_sender().send(WorkerCommand::Show {
            title,
            body,
            tag,
            group: APP_NOTIFICATION_IDENTITY.to_string(),
            chat_id: notification.chat_id,
        });
    }

    pub(super) fn submit_dismiss(tag: String) {
        let _ = worker_sender().send(WorkerCommand::Dismiss {
            tag,
            group: APP_NOTIFICATION_IDENTITY.to_string(),
        });
    }

    pub(super) fn show_direct(
        title: &str,
        body: &str,
        raw_tag: &str,
        group: &str,
        chat_id: Option<ChatId>,
    ) -> Result<(), String> {
        ensure_identity_once();
        set_process_aumid()?;

        let toast = create_toast(title, body, raw_tag, group, chat_id)?;
        let app_id: HSTRING = APP_NOTIFICATION_IDENTITY.into();

        let notifier = ToastNotificationManager::CreateToastNotifierWithId(&app_id)
            .map_err(|error| error.to_string())?;

        notifier.Show(&toast).map_err(|error| error.to_string())
    }

    fn worker_sender() -> &'static Sender<WorkerCommand> {
        static WORKER: OnceLock<Sender<WorkerCommand>> = OnceLock::new();

        WORKER.get_or_init(|| {
            let (tx, rx) = channel::<WorkerCommand>();

            let _ = thread::Builder::new()
                .name("nmd-notifications".to_string())
                .spawn(move || {
                    // MTA lets WinRT deliver Activated callbacks on RPC threads without a Win32
                    // message loop while this worker blocks on `rx.recv()`.
                    let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };

                    let should_uninit = com.is_ok();

                    let mut state = WorkerState::new();

                    for cmd in rx {
                        match cmd {
                            WorkerCommand::Show {
                                title,
                                body,
                                tag,
                                group,
                                chat_id,
                            } => {
                                if let Err(err) = state.show(&title, &body, &tag, &group, chat_id) {
                                    tracing::debug!(
                                        error = %err,
                                        "windows toast notification delivery skipped"
                                    );
                                }
                            }
                            WorkerCommand::Dismiss { tag, group } => {
                                if let Err(err) = state.dismiss(&tag, &group) {
                                    tracing::debug!(
                                        error = %err,
                                        "windows toast notification dismiss skipped"
                                    );
                                }
                            }
                        }
                    }

                    if should_uninit {
                        unsafe { CoUninitialize() };
                    }
                });

            tx
        })
    }

    fn create_toast(
        title: &str,
        body: &str,
        raw_tag: &str,
        group: &str,
        chat_id: Option<ChatId>,
    ) -> Result<ToastNotification, String> {
        let xml = XmlDocument::new().map_err(|error| error.to_string())?;

        xml.LoadXml(&build_windows_toast_xml(title, body).into())
            .map_err(|error| error.to_string())?;

        let toast =
            ToastNotification::CreateToastNotification(&xml).map_err(|error| error.to_string())?;

        let tag = normalize_toast_tag(raw_tag);

        if !tag.is_empty() {
            toast
                .SetTag(&tag.into())
                .map_err(|error| error.to_string())?;
        }

        if !group.is_empty() {
            toast
                .SetGroup(&group.into())
                .map_err(|error| error.to_string())?;
        }

        toast
            .Activated(&TypedEventHandler::<ToastNotification, IInspectable>::new(
                move |_sender, _args| {
                    emit_notification_activation(chat_id.clone());

                    Ok(())
                },
            ))
            .map_err(|error| error.to_string())?;

        Ok(toast)
    }

    fn set_process_aumid() -> Result<(), String> {
        let app_id: HSTRING = APP_NOTIFICATION_IDENTITY.into();

        unsafe { SetCurrentProcessExplicitAppUserModelID(&app_id) }
            .map_err(|error| error.to_string())
    }

    fn shortcut_path() -> Result<PathBuf, String> {
        let app_data: PathBuf = env::var_os("APPDATA")
            .ok_or("APPDATA is unavailable")?
            .into();

        Ok(app_data
            .join("Microsoft")
            .join("Windows")
            .join("Start Menu")
            .join("Programs")
            .join(SHORTCUT_FILE_NAME))
    }

    fn ensure_identity_once() {
        static REGISTERED: Once = Once::new();

        REGISTERED.call_once(|| {
            let Ok(exe_path) = env::current_exe() else {
                return;
            };

            let Ok(shortcut) = shortcut_path() else {
                return;
            };

            // ShellLink uses apartment-threaded COM; run shortcut sync on a short STA thread so
            // MTA callers never fail with RPC_E_CHANGED_MODE.
            let handle = thread::Builder::new()
                .name("nmd-shortcut-sync".to_string())
                .spawn(move || ensure_identity_at(&exe_path, &shortcut));

            match handle {
                Ok(join) => {
                    if let Ok(Err(err)) = join.join() {
                        tracing::debug!(error = %err, "failed to register Windows notification shortcut");
                    }
                }
                Err(err) => {
                    tracing::debug!(error = %err, "failed to spawn Windows shortcut sync thread");
                }
            }
        });
    }

    pub(super) fn ensure_identity_at(exe_path: &Path, shortcut: &Path) -> Result<(), String> {
        if let Some(parent) = shortcut.parent() {
            fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }

        let initialized = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };

        let should_uninit = if initialized.is_ok() {
            true
        } else if initialized == RPC_E_CHANGED_MODE {
            false
        } else {
            return Err(WindowsError::from_hresult(initialized).to_string());
        };

        let result = sync_shortcut_in_com(exe_path, shortcut).map_err(|error| error.to_string());

        if should_uninit {
            unsafe { CoUninitialize() };
        }

        result
    }

    fn sync_shortcut_in_com(exe_path: &Path, shortcut: &Path) -> Result<(), WindowsError> {
        if shortcut.is_file() && shortcut_matches_identity(exe_path, shortcut).unwrap_or(false) {
            return Ok(());
        }

        write_shortcut(exe_path, shortcut)
    }

    pub(super) fn shortcut_matches_identity(
        exe_path: &Path,
        shortcut: &Path,
    ) -> Result<bool, WindowsError> {
        unsafe {
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
            let persist: IPersistFile = link.cast()?;
            let shortcut_h: HSTRING = shortcut.to_string_lossy().as_ref().into();

            persist.Load(&shortcut_h, STGM_READ)?;

            let mut target_buf = [0u16; 1024];

            link.GetPath(&mut target_buf, ptr::null_mut(), 0)?;

            let nul_pos = target_buf
                .iter()
                .position(|&ch| ch == 0)
                .unwrap_or(target_buf.len());

            let target = String::from_utf16_lossy(&target_buf[..nul_pos]);
            let expected = exe_path.to_string_lossy();

            if !target.eq_ignore_ascii_case(expected.as_ref()) {
                return Ok(false);
            }

            let store: IPropertyStore = link.cast()?;
            let actual_app_id = store.GetValue(&APP_ID_KEY)?;

            Ok(actual_app_id.to_string() == APP_NOTIFICATION_IDENTITY)
        }
    }

    fn write_shortcut(exe_path: &Path, shortcut: &Path) -> Result<(), WindowsError> {
        unsafe {
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
            let exe: HSTRING = exe_path.to_string_lossy().as_ref().into();

            link.SetPath(&exe)?;
            link.SetIconLocation(&exe, 0)?;

            let store: IPropertyStore = link.cast()?;
            let app_id: PROPVARIANT = APP_NOTIFICATION_IDENTITY.into();

            store.SetValue(&APP_ID_KEY, &app_id)?;
            store.Commit()?;

            let persist: IPersistFile = link.cast()?;
            let shortcut_h: HSTRING = shortcut.to_string_lossy().as_ref().into();

            persist.Save(&shortcut_h, true)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phase_notification_respects_foreground_state_and_preferences() {
        // Foreground active chat stays silent even when preferences are enabled.
        assert_eq!(
            evaluate_phase_notification(PhaseNotificationInput {
                prev_phase: ChatPhase::Prompting,
                next_phase: ChatPhase::Ready,
                is_foreground_chat: true,
                notify_on_turn_complete: true,
                notify_on_approval: true,
            }),
            None
        );

        // Background turn completion emits TurnComplete when enabled.
        assert_eq!(
            evaluate_phase_notification(PhaseNotificationInput {
                prev_phase: ChatPhase::Prompting,
                next_phase: ChatPhase::Ready,
                is_foreground_chat: false,
                notify_on_turn_complete: true,
                notify_on_approval: false,
            }),
            Some(DesktopNotificationKind::TurnComplete)
        );

        // Initial connect Starting -> Ready must not fire turn completion alert.
        assert_eq!(
            evaluate_phase_notification(PhaseNotificationInput {
                prev_phase: ChatPhase::Starting,
                next_phase: ChatPhase::Ready,
                is_foreground_chat: false,
                notify_on_turn_complete: true,
                notify_on_approval: true,
            }),
            None
        );

        // User cancellation Cancelling -> Ready must not fire turn completion alert.
        assert_eq!(
            evaluate_phase_notification(PhaseNotificationInput {
                prev_phase: ChatPhase::Cancelling,
                next_phase: ChatPhase::Ready,
                is_foreground_chat: false,
                notify_on_turn_complete: true,
                notify_on_approval: true,
            }),
            None
        );

        // Entering AwaitingPermission in background or unfocused window emits ApprovalNeeded.
        assert_eq!(
            evaluate_phase_notification(PhaseNotificationInput {
                prev_phase: ChatPhase::Prompting,
                next_phase: ChatPhase::AwaitingPermission,
                is_foreground_chat: false,
                notify_on_turn_complete: false,
                notify_on_approval: true,
            }),
            Some(DesktopNotificationKind::ApprovalNeeded)
        );

        // Disabled preference suppresses notifications.
        assert_eq!(
            evaluate_phase_notification(PhaseNotificationInput {
                prev_phase: ChatPhase::Prompting,
                next_phase: ChatPhase::AwaitingPermission,
                is_foreground_chat: false,
                notify_on_turn_complete: true,
                notify_on_approval: false,
            }),
            None
        );

        let blank = DesktopNotification {
            kind: DesktopNotificationKind::TurnComplete,
            chat_id: None,
            title: "   ".to_string(),
            body: "ignored".to_string(),
        };

        assert_eq!(format_notification_payload(&blank), None);

        let long_title = "测".repeat(MAX_TITLE_CHARS + 20);
        let long_body = "x".repeat(MAX_BODY_CHARS + 20);

        let (fmt_title, fmt_body) = format_notification_payload(&DesktopNotification {
            kind: DesktopNotificationKind::ApprovalNeeded,
            chat_id: Some(ChatId::from("chat-1")),
            title: long_title,
            body: long_body,
        })
        .expect("formatted payload");

        assert_eq!(fmt_title.chars().count(), MAX_TITLE_CHARS);
        assert!(fmt_title.ends_with('…'));
        assert_eq!(fmt_body.chars().count(), MAX_BODY_CHARS);
        assert!(fmt_body.ends_with('…'));
    }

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

        let target = ChatId::from("chat-toast-click");

        emit_notification_activation(Some(target.clone()));

        assert_eq!(rx.try_recv().ok(), Some(Some(target)));

        let mut replacement_rx = subscribe_notification_activations();

        emit_notification_activation(None);

        assert_eq!(replacement_rx.try_recv().ok(), Some(None));
    }

    #[cfg(windows)]
    #[test]
    fn windows_shortcut_registration_writes_and_verifies_aumid_in_temp_dir() {
        use std::fs;

        use tempfile::TempDir;
        use windows::Win32::System::Com::{
            COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize,
        };

        let dir = TempDir::new().expect("temp dir");
        let exe_a = dir.path().join("NiuMaDevA.exe");
        let exe_b = dir.path().join("NiuMaDevB.exe");
        let shortcut = dir.path().join("NiuMaDev.lnk");

        fs::write(&exe_a, b"stub-a").expect("write stub exe A");
        fs::write(&exe_b, b"stub-b").expect("write stub exe B");

        windows_native::ensure_identity_at(&exe_a, &shortcut).expect("write initial shortcut");

        assert!(shortcut.is_file());

        let com = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };

        assert!(
            windows_native::shortcut_matches_identity(&exe_a, &shortcut)
                .expect("read back shortcut"),
            "shortcut must match exe A and NiuMaDev AUMID"
        );
        assert!(
            !windows_native::shortcut_matches_identity(&exe_b, &shortcut)
                .expect("compare against exe B"),
            "shortcut targeting exe A must not match exe B"
        );

        if com.is_ok() {
            unsafe { CoUninitialize() };
        }

        // Re-running with a moved exe path updates the shortcut in place.
        windows_native::ensure_identity_at(&exe_b, &shortcut).expect("update shortcut for exe B");

        let com2 = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };

        assert!(
            windows_native::shortcut_matches_identity(&exe_b, &shortcut)
                .expect("verify updated shortcut"),
            "shortcut must update to exe B when executable moves"
        );

        if com2.is_ok() {
            unsafe { CoUninitialize() };
        }
    }
}
