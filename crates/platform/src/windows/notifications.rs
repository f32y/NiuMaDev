//! Windows WinRT Toast notifications, AUMID registration, and Start Menu shortcut sync.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Once, OnceLock};
use std::{env, fs, ptr, thread};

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
use windows::Win32::UI::Shell::{IShellLinkW, SetCurrentProcessExplicitAppUserModelID, ShellLink};
use windows::core::{Error as WindowsError, GUID, HSTRING, IInspectable, Interface};

use crate::notifications::{
    OsNotification, active_notification_identity, build_windows_toast_xml,
    emit_notification_activation, normalize_toast_tag,
};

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

    let _ = worker_sender().send(WorkerCommand::Show {
        title: notification.title,
        body: notification.body,
        tag,
        group: app_id.to_string(),
        activation_id: notification.activation_id,
    });
}

pub(crate) fn submit_dismiss(tag: String) {
    let app_id = active_notification_identity().app_id;

    let _ = worker_sender().send(WorkerCommand::Dismiss {
        tag,
        group: app_id.to_string(),
    });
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
                            activation_id,
                        } => {
                            if let Err(err) = state.show(&title, &body, &tag, &group, activation_id)
                            {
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

pub(crate) fn ensure_identity_at(exe_path: &Path, shortcut: &Path) -> Result<(), String> {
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
    use std::fs;

    use tempfile::TempDir;
    use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};

    use super::{ensure_identity_at, shortcut_matches_identity};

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
}
