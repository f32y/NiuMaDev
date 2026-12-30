//! Windows WinRT Toast notifications, AUMID registration, and Start Menu shortcut sync.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Once, OnceLock};
use std::{env, fs, ptr};

use parking_lot::Mutex;
use windows::Data::Xml::Dom::XmlDocument;
use windows::Foundation::TypedEventHandler;
use windows::UI::Notifications::{ToastNotification, ToastNotificationManager, ToastNotifier};
use windows::Win32::Foundation::{PROPERTYKEY, RPC_E_CHANGED_MODE};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
    IPersistFile, STGM_READ,
};
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
use windows::Win32::UI::Shell::{IShellLinkW, SetCurrentProcessExplicitAppUserModelID, ShellLink};
use windows::core::{Error as WindowsError, GUID, HSTRING, IInspectable, Interface};

use crate::notifications::{
    OsNotification, active_notification_identity, build_windows_toast_xml,
    emit_notification_activation, normalize_toast_tag,
};
use crate::windows::thread_pool::{ThreadPoolPriority, WindowsThreadPool};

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
        activation_id: Option<String>,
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
        let app_id: HSTRING = active_notification_identity().app_id.into();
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
        activation_id: Option<String>,
    ) -> Result<(), String> {
        let toast = create_toast(title, body, raw_tag, group, activation_id)?;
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

        let app_id = active_notification_identity().app_id;

        ToastNotificationManager::History()
            .and_then(|history| {
                history.RemoveGroupedTagWithId(&tag.into(), &group.into(), &app_id.into())
            })
            .map_err(|error| error.to_string())
    }
}

pub(crate) fn init_process_aumid() {
    if let Err(err) = set_process_aumid() {
        tracing::debug!(error = %err, "failed to set Windows AppUserModelID");
    }
}

pub(crate) fn submit_show(notification: OsNotification) {
    let tag = notification.tag.unwrap_or_default();
    let app_id = active_notification_identity().app_id;

    dispatcher().enqueue(WorkerCommand::Show {
        title: notification.title,
        body: notification.body,
        tag,
        group: app_id.to_string(),
        activation_id: notification.activation_id,
    });
}

pub(crate) fn submit_dismiss(tag: String) {
    let app_id = active_notification_identity().app_id;

    dispatcher().enqueue(WorkerCommand::Dismiss {
        tag,
        group: app_id.to_string(),
    });
}

struct ComMtaGuard {
    should_uninit: bool,
}

impl ComMtaGuard {
    fn enter() -> Self {
        // WinRT Toast APIs require MTA; thread pool workers may already be MTA (`S_FALSE`) or
        // uninitialized (`S_OK`), and both require a paired `CoUninitialize` on exit.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self {
            should_uninit: hr.is_ok(),
        }
    }
}

impl Drop for ComMtaGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe { CoUninitialize() };
        }
    }
}

struct SerialPoolQueue<T> {
    pending: VecDeque<T>,
    draining: bool,
}

struct DrainResetGuard<'a, T> {
    queue: &'a Mutex<SerialPoolQueue<T>>,
    completed: bool,
}

impl<T> Drop for DrainResetGuard<'_, T> {
    fn drop(&mut self) {
        if !self.completed {
            self.queue.lock().draining = false;
        }
    }
}

struct NotificationDispatcher {
    pool: WindowsThreadPool,
    queue: Mutex<SerialPoolQueue<WorkerCommand>>,
    state: Mutex<WorkerState>,
}

impl NotificationDispatcher {
    fn new() -> Self {
        Self {
            pool: WindowsThreadPool::process_default(),
            queue: Mutex::new(SerialPoolQueue {
                pending: VecDeque::new(),
                draining: false,
            }),
            state: Mutex::new(WorkerState::new()),
        }
    }

    fn enqueue(&'static self, cmd: WorkerCommand) {
        let should_submit = {
            let mut queue = self.queue.lock();
            queue.pending.push_back(cmd);

            if queue.draining {
                false
            } else {
                queue.draining = true;
                true
            }
        };

        if should_submit
            && let Err(error) = self.pool.submit(ThreadPoolPriority::Low, false, move || {
                self.drain();
            })
        {
            self.queue.lock().draining = false;
            tracing::debug!(?error, "failed to submit Windows notification task");
        }
    }

    fn drain(&self) {
        let _com_guard = ComMtaGuard::enter();
        let mut reset_guard = DrainResetGuard {
            queue: &self.queue,
            completed: false,
        };
        let mut state = self.state.lock();

        loop {
            let cmd = {
                let mut queue = self.queue.lock();

                match queue.pending.pop_front() {
                    Some(cmd) => cmd,
                    None => {
                        queue.draining = false;
                        reset_guard.completed = true;
                        break;
                    }
                }
            };

            match cmd {
                WorkerCommand::Show {
                    title,
                    body,
                    tag,
                    group,
                    activation_id,
                } => {
                    if let Err(err) = state.show(&title, &body, &tag, &group, activation_id) {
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
    }
}

fn dispatcher() -> &'static NotificationDispatcher {
    static DISPATCHER: OnceLock<NotificationDispatcher> = OnceLock::new();

    DISPATCHER.get_or_init(NotificationDispatcher::new)
}

fn create_toast(
    title: &str,
    body: &str,
    raw_tag: &str,
    group: &str,
    activation_id: Option<String>,
) -> Result<ToastNotification, String> {
    let xml = XmlDocument::new().map_err(|error| error.to_string())?;
    let app_id = active_notification_identity().app_id;
    xml.LoadXml(&build_windows_toast_xml(app_id, title, body).into())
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
                emit_notification_activation(activation_id.clone());
                Ok(())
            },
        ))
        .map_err(|error| error.to_string())?;

    Ok(toast)
}

fn set_process_aumid() -> Result<(), String> {
    let app_id: HSTRING = active_notification_identity().app_id.into();
    unsafe { SetCurrentProcessExplicitAppUserModelID(&app_id) }.map_err(|error| error.to_string())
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
        .join(active_notification_identity().shortcut_file_name))
}

pub(crate) fn ensure_identity_once() {
    static REGISTERED: Once = Once::new();

    REGISTERED.call_once(|| {
        let Ok(exe_path) = env::current_exe() else {
            return;
        };
        let Ok(shortcut) = shortcut_path() else {
            return;
        };

        // `CLSID_ShellLink` registers `ThreadingModel = Both`, so shortcut sync runs inline on
        // the calling background/thread-pool worker without spawning a dedicated STA thread.
        if let Err(err) = ensure_identity_at(&exe_path, &shortcut) {
            tracing::debug!(error = %err, "failed to register Windows notification shortcut");
        }
    });
}

pub(crate) fn ensure_identity_at(exe_path: &Path, shortcut: &Path) -> Result<(), String> {
    if let Some(parent) = shortcut.parent() {
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }

    // `CLSID_ShellLink` supports `ThreadingModel = Both`: initialize MTA when uninitialized, or
    // reuse the caller's existing apartment (`RPC_E_CHANGED_MODE` if already STA).
    let initialized = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };

    let should_uninit = if initialized.is_ok() {
        true
    } else if initialized == RPC_E_CHANGED_MODE {
        false
    } else {
        return Err(WindowsError::from_hresult(initialized).to_string());
    };

    let _com_guard = ComMtaGuard { should_uninit };

    sync_shortcut_in_com(exe_path, shortcut).map_err(|error| error.to_string())
}

fn sync_shortcut_in_com(exe_path: &Path, shortcut: &Path) -> Result<(), WindowsError> {
    if shortcut.is_file() && shortcut_matches_identity(exe_path, shortcut).unwrap_or(false) {
        return Ok(());
    }
    write_shortcut(exe_path, shortcut)
}

pub(crate) fn shortcut_matches_identity(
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
        Ok(actual_app_id.to_string() == active_notification_identity().app_id)
    }
}

fn write_shortcut(exe_path: &Path, shortcut: &Path) -> Result<(), WindowsError> {
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        let exe: HSTRING = exe_path.to_string_lossy().as_ref().into();
        link.SetPath(&exe)?;
        link.SetIconLocation(&exe, 0)?;
        let store: IPropertyStore = link.cast()?;
        let app_id: PROPVARIANT = active_notification_identity().app_id.into();
        store.SetValue(&APP_ID_KEY, &app_id)?;
        store.Commit()?;
        let persist: IPersistFile = link.cast()?;
        let shortcut_h: HSTRING = shortcut.to_string_lossy().as_ref().into();
        persist.Save(&shortcut_h, true)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::fs;
    use std::sync::{Arc, mpsc};
    use std::time::Duration;

    use parking_lot::Mutex;
    use tempfile::TempDir;
    use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};

    use super::{
        ComMtaGuard, DrainResetGuard, SerialPoolQueue, ensure_identity_at,
        shortcut_matches_identity,
    };
    use crate::windows::thread_pool::{ThreadPoolPriority, WindowsThreadPool};

    #[test]
    fn windows_shortcut_registration_writes_and_verifies_aumid_in_temp_dir() {
        let dir = TempDir::new().expect("temp dir");
        let exe_a = dir.path().join("NiuMaDevA.exe");
        let exe_b = dir.path().join("NiuMaDevB.exe");
        let shortcut = dir.path().join("NiuMaDev.lnk");
        fs::write(&exe_a, b"stub-a").expect("write stub exe A");
        fs::write(&exe_b, b"stub-b").expect("write stub exe B");

        ensure_identity_at(&exe_a, &shortcut).expect("write initial shortcut");
        assert!(shortcut.is_file());
        let com = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        assert!(
            shortcut_matches_identity(&exe_a, &shortcut).expect("read back shortcut"),
            "shortcut must match exe A and NiuMaDev AUMID"
        );
        assert!(
            !shortcut_matches_identity(&exe_b, &shortcut).expect("compare against exe B"),
            "shortcut targeting exe A must not match exe B"
        );

        if com.is_ok() {
            unsafe { CoUninitialize() };
        }

        // Re-running with a moved exe path updates the shortcut in place.
        ensure_identity_at(&exe_b, &shortcut).expect("update shortcut for exe B");
        let com2 = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        assert!(
            shortcut_matches_identity(&exe_b, &shortcut).expect("verify updated shortcut"),
            "shortcut must update to exe B when executable moves"
        );

        if com2.is_ok() {
            unsafe { CoUninitialize() };
        }
    }

    #[test]
    fn windows_shortcut_registration_works_in_mta_on_default_thread_pool() {
        let dir = TempDir::new().expect("temp dir");
        let exe = dir.path().join("NiuMaDevMta.exe");
        let shortcut = dir.path().join("NiuMaDevMta.lnk");
        fs::write(&exe, b"stub-mta").expect("write stub exe");

        let pool = WindowsThreadPool::process_default();
        let (tx, rx) = mpsc::channel();
        let exe_clone = exe.clone();
        let shortcut_clone = shortcut.clone();

        pool.submit(ThreadPoolPriority::Low, false, move || {
            let _com = ComMtaGuard::enter();
            let result = ensure_identity_at(&exe_clone, &shortcut_clone).and_then(|()| {
                shortcut_matches_identity(&exe_clone, &shortcut_clone)
                    .map_err(|error| error.to_string())
            });
            let _ = tx.send(result);
        })
        .expect("submit MTA shortcut sync");

        let matched = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("MTA shortcut sync should finish")
            .expect("IShellLink should succeed in MTA on default thread pool");
        assert!(matched);
    }

    #[test]
    fn notification_serial_pool_queue_drains_in_fifo_order_and_resets_idle() {
        let pool = WindowsThreadPool::process_default();
        let queue = Arc::new(Mutex::new(SerialPoolQueue::<usize> {
            pending: VecDeque::new(),
            draining: false,
        }));
        let order = Arc::new(Mutex::new(Vec::new()));
        let (done_tx, done_rx) = mpsc::channel();

        let enqueue = |value: usize, notify_on: usize| {
            let should_submit = {
                let mut q = queue.lock();
                q.pending.push_back(value);

                if q.draining {
                    false
                } else {
                    q.draining = true;
                    true
                }
            };

            if should_submit {
                let queue = Arc::clone(&queue);
                let order = Arc::clone(&order);
                let done_tx = done_tx.clone();

                pool.submit(ThreadPoolPriority::Low, false, move || {
                    let _com = ComMtaGuard::enter();
                    let mut reset = DrainResetGuard {
                        queue: &queue,
                        completed: false,
                    };

                    loop {
                        let item = {
                            let mut q = queue.lock();

                            match q.pending.pop_front() {
                                Some(item) => item,
                                None => {
                                    q.draining = false;
                                    reset.completed = true;
                                    break;
                                }
                            }
                        };

                        order.lock().push(item);
                    }

                    if order.lock().len() >= notify_on {
                        let _ = done_tx.send(());
                    }
                })
                .expect("submit serial drain task");
            }
        };

        // First burst.
        for i in 0..8 {
            enqueue(i, 8);
        }

        done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("first burst should drain");

        // Second burst after returning to idle re-arms draining cleanly.
        for i in 8..16 {
            enqueue(i, 16);
        }

        done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("second burst should drain");

        assert_eq!(*order.lock(), (0..16).collect::<Vec<_>>());
    }
}
