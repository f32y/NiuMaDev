use std::os::raw::c_void;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::NonNull;
use std::sync::Once;
use std::{ptr, slice, str};

use image::{ImageFormat, load_from_memory_with_format};
use libghostty_vt_sys::{
    Allocator as VtAllocator, ClipboardLocation as VtClipboardLocation,
    ClipboardWrite as VtClipboardWrite, ClipboardWriteReply as VtClipboardWriteReply,
    ClipboardWriteResult as VtClipboardWriteResult, String as VtString,
    SysDecodePngFn as VtSysDecodePngFn, SysImage as VtSysImage, SysOption as VtSysOption,
    Terminal as VtTerminal, TerminalBellFn as VtTerminalBellFn,
    TerminalClipboardWriteFn as VtTerminalClipboardWriteFn,
    TerminalDesktopNotification as VtDesktopNotification,
    TerminalDesktopNotificationFn as VtTerminalDesktopNotificationFn,
    TerminalOption as VtTerminalOption, TerminalProgressReport as VtProgressReport,
    TerminalProgressReportFn as VtTerminalProgressReportFn,
    TerminalProgressState as VtProgressState, TerminalPwdChangedFn as VtTerminalPwdChangedFn,
    TerminalTitleChangedFn as VtTerminalTitleChangedFn, TerminalWritePtyFn as VtTerminalWritePtyFn,
    TerminalXtversionFn as VtTerminalXtversionFn, ghostty_alloc, ghostty_sys_set,
    ghostty_terminal_set, sized as vt_sized,
};

use crate::ghostty::types::{ClipboardKind, ProgressReport, ProgressState};

const XTVERSION_REPLY: &[u8] = b"NiuMaDev 3";

/// Synchronous side-effect buffer filled by libghostty-vt callbacks during `write_vt`.
/// Owned inside a `Box` so its heap address stays fixed across terminal moves.
#[derive(Default)]
pub(crate) struct Callbacks {
    pub(crate) pty_writes: Vec<u8>,
    pub(crate) bell_count: u32,
    pub(crate) clipboard_writes: Vec<(ClipboardKind, String)>,
    pub(crate) progress: Option<ProgressReport>,
    pub(crate) progress_active: bool,
    pub(crate) notifications: Vec<(String, String)>,
    pub(crate) title_changed: bool,
    pub(crate) pwd_changed: bool,
}

/// Registers process-global PNG decoding once so Kitty `f=100` payloads decode via `image`.
pub(crate) fn register_png_decoder() {
    static REGISTERED: Once = Once::new();

    REGISTERED.call_once(|| unsafe {
        let cb: VtSysDecodePngFn = Some(decode_png_cb);

        let _ = ghostty_sys_set(
            VtSysOption::DECODE_PNG,
            cb.map_or(ptr::null(), |f| f as *const c_void),
        );
    });
}

/// Installs synchronous callbacks on `terminal`. The returned `NonNull<Callbacks>`
/// owns a heap allocation from `Box::into_raw` that must be reclaimed via `Box::from_raw`
/// only after `ghostty_terminal_free(terminal)` completes.
pub(crate) unsafe fn install_callbacks(terminal: VtTerminal) -> NonNull<Callbacks> {
    let raw = Box::into_raw(Box::new(Callbacks::default()));
    let userdata = raw.cast::<c_void>();

    // Bind each callback to its generated C typedef before erasing to `*const c_void`
    // so any upstream signature change fails at compile time.
    let write_pty: VtTerminalWritePtyFn = Some(write_pty_cb);
    let bell: VtTerminalBellFn = Some(bell_cb);
    let xtversion: VtTerminalXtversionFn = Some(xtversion_cb);
    let clipboard_write: VtTerminalClipboardWriteFn = Some(clipboard_write_cb);
    let progress_report: VtTerminalProgressReportFn = Some(progress_report_cb);
    let desktop_notification: VtTerminalDesktopNotificationFn = Some(desktop_notification_cb);
    let title_changed: VtTerminalTitleChangedFn = Some(title_changed_cb);
    let pwd_changed: VtTerminalPwdChangedFn = Some(pwd_changed_cb);

    unsafe {
        ghostty_terminal_set(terminal, VtTerminalOption::USERDATA, userdata);

        ghostty_terminal_set(
            terminal,
            VtTerminalOption::WRITE_PTY,
            write_pty.map_or(ptr::null(), |f| f as *const c_void),
        );

        ghostty_terminal_set(
            terminal,
            VtTerminalOption::BELL,
            bell.map_or(ptr::null(), |f| f as *const c_void),
        );

        ghostty_terminal_set(
            terminal,
            VtTerminalOption::XTVERSION,
            xtversion.map_or(ptr::null(), |f| f as *const c_void),
        );

        ghostty_terminal_set(
            terminal,
            VtTerminalOption::CLIPBOARD_WRITE,
            clipboard_write.map_or(ptr::null(), |f| f as *const c_void),
        );

        ghostty_terminal_set(
            terminal,
            VtTerminalOption::PROGRESS_REPORT,
            progress_report.map_or(ptr::null(), |f| f as *const c_void),
        );

        ghostty_terminal_set(
            terminal,
            VtTerminalOption::DESKTOP_NOTIFICATION,
            desktop_notification.map_or(ptr::null(), |f| f as *const c_void),
        );

        ghostty_terminal_set(
            terminal,
            VtTerminalOption::TITLE_CHANGED,
            title_changed.map_or(ptr::null(), |f| f as *const c_void),
        );

        ghostty_terminal_set(
            terminal,
            VtTerminalOption::PWD_CHANGED,
            pwd_changed.map_or(ptr::null(), |f| f as *const c_void),
        );
    }

    // SAFETY: `Box::into_raw` always returns a non-null pointer.
    unsafe { NonNull::new_unchecked(raw) }
}

unsafe extern "C" fn xtversion_cb(_terminal: VtTerminal, _userdata: *mut c_void) -> VtString {
    VtString {
        ptr: XTVERSION_REPLY.as_ptr(),
        len: XTVERSION_REPLY.len(),
    }
}

unsafe extern "C" fn title_changed_cb(_terminal: VtTerminal, userdata: *mut c_void) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if userdata.is_null() {
            return;
        }

        let cb = unsafe { &mut *(userdata.cast::<Callbacks>()) };

        cb.title_changed = true;
    }));
}

unsafe extern "C" fn pwd_changed_cb(_terminal: VtTerminal, userdata: *mut c_void) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if userdata.is_null() {
            return;
        }

        let cb = unsafe { &mut *(userdata.cast::<Callbacks>()) };

        cb.pwd_changed = true;
    }));
}

unsafe extern "C" fn write_pty_cb(
    _terminal: VtTerminal,
    userdata: *mut c_void,
    data: *const u8,
    len: usize,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if userdata.is_null() || data.is_null() || len == 0 {
            return;
        }

        let cb = unsafe { &mut *(userdata.cast::<Callbacks>()) };

        cb.pty_writes
            .extend_from_slice(unsafe { slice::from_raw_parts(data, len) });
    }));
}

unsafe extern "C" fn bell_cb(_terminal: VtTerminal, userdata: *mut c_void) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if userdata.is_null() {
            return;
        }

        let cb = unsafe { &mut *(userdata.cast::<Callbacks>()) };

        cb.bell_count = cb.bell_count.saturating_add(1);
    }));
}

unsafe extern "C" fn progress_report_cb(
    _terminal: VtTerminal,
    userdata: *mut c_void,
    report: *const VtProgressReport,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if userdata.is_null() || report.is_null() {
            return;
        }

        let report = unsafe { &*report };

        let state = match report.state {
            VtProgressState::REMOVE => ProgressState::Remove,
            VtProgressState::SET => ProgressState::Set,
            VtProgressState::ERROR => ProgressState::Error,
            VtProgressState::INDETERMINATE => ProgressState::Indeterminate,
            VtProgressState::PAUSE => ProgressState::Pause,
            _ => return,
        };

        let progress = u8::try_from(report.progress)
            .ok()
            .map(|value| value.min(100));

        let cb = unsafe { &mut *(userdata.cast::<Callbacks>()) };

        cb.progress_active = state != ProgressState::Remove;
        cb.progress = Some(ProgressReport { state, progress });
    }));
}

unsafe extern "C" fn desktop_notification_cb(
    _terminal: VtTerminal,
    userdata: *mut c_void,
    notification: *const VtDesktopNotification,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if userdata.is_null() || notification.is_null() {
            return;
        }

        let notification = unsafe { &*notification };

        let text = |value: &VtString| {
            unsafe { vt_string_bytes(value) }
                .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
        };

        let (Some(title), Some(body)) = (text(&notification.title), text(&notification.body))
        else {
            return;
        };

        let cb = unsafe { &mut *(userdata.cast::<Callbacks>()) };

        cb.notifications.push((title, body));
    }));
}

unsafe extern "C" fn clipboard_write_cb(
    _terminal: VtTerminal,
    userdata: *mut c_void,
    write: *const VtClipboardWrite,
) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if write.is_null() {
            return;
        }

        let write_ref = unsafe { &*write };

        let result = if userdata.is_null() {
            VtClipboardWriteResult::INVALID_DATA
        } else {
            handle_clipboard_write(userdata, write_ref)
        };

        if let Some(reply_fn) = write_ref.reply {
            let mut reply = vt_sized!(VtClipboardWriteReply);

            reply.result = result;

            unsafe { reply_fn(write, &reply) };
        }
    }));
}

fn handle_clipboard_write(
    userdata: *mut c_void,
    write: &VtClipboardWrite,
) -> VtClipboardWriteResult::Type {
    let kind = match write.location {
        VtClipboardLocation::STANDARD => ClipboardKind::Standard,
        VtClipboardLocation::SELECTION | VtClipboardLocation::PRIMARY => ClipboardKind::Selection,
        _ => return VtClipboardWriteResult::UNSUPPORTED,
    };

    let cb = unsafe { &mut *(userdata.cast::<Callbacks>()) };

    if write.contents_len == 0 {
        cb.clipboard_writes.push((kind, String::new()));

        return VtClipboardWriteResult::SUCCESS;
    }

    if write.contents.is_null() {
        return VtClipboardWriteResult::INVALID_DATA;
    }

    let contents = unsafe { slice::from_raw_parts(write.contents, write.contents_len) };

    for content in contents {
        let Some(mime) = (unsafe { vt_string_bytes(&content.mime) }) else {
            return VtClipboardWriteResult::INVALID_DATA;
        };

        if mime != b"text/plain" && !mime.starts_with(b"text/plain;") {
            continue;
        }

        let Some(data) = (unsafe { vt_string_bytes(&content.data) }) else {
            return VtClipboardWriteResult::INVALID_DATA;
        };

        let Ok(text) = str::from_utf8(data) else {
            return VtClipboardWriteResult::INVALID_DATA;
        };

        cb.clipboard_writes.push((kind, text.to_owned()));

        return VtClipboardWriteResult::SUCCESS;
    }

    VtClipboardWriteResult::UNSUPPORTED
}

unsafe fn vt_string_bytes(value: &VtString) -> Option<&[u8]> {
    if value.len == 0 {
        return Some(&[]);
    }

    if value.ptr.is_null() {
        return None;
    }

    Some(unsafe { slice::from_raw_parts(value.ptr, value.len) })
}

unsafe extern "C" fn decode_png_cb(
    _userdata: *mut c_void,
    allocator: *const VtAllocator,
    data: *const u8,
    data_len: usize,
    out: *mut VtSysImage,
) -> bool {
    catch_unwind(AssertUnwindSafe(|| {
        if data.is_null() || out.is_null() {
            return false;
        }

        let bytes = unsafe { slice::from_raw_parts(data, data_len) };

        let img = match load_from_memory_with_format(bytes, ImageFormat::Png) {
            Ok(img) => img.to_rgba8(),
            Err(_) => return false,
        };

        let (width, height) = (img.width(), img.height());
        let rgba = img.into_raw();

        let buf = unsafe { ghostty_alloc(allocator, rgba.len()) };

        if buf.is_null() {
            return false;
        }

        unsafe {
            ptr::copy_nonoverlapping(rgba.as_ptr(), buf, rgba.len());

            *out = VtSysImage {
                width,
                height,
                data: buf,
                data_len: rgba.len(),
            };
        }

        true
    }))
    .unwrap_or(false)
}
