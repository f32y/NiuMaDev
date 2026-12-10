#![allow(non_snake_case)]

use std::ffi::c_void;
use std::iter::once;
use std::mem::size_of;
use std::path::PathBuf;
use std::process::Command;
use std::ptr;
use std::sync::atomic::{AtomicPtr, AtomicU32, Ordering};

use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use windows::Win32::Foundation::{
    CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, E_NOINTERFACE, E_POINTER, HINSTANCE, S_FALSE,
    S_OK,
};
use windows::Win32::System::Com::{
    CoTaskMemAlloc, CoTaskMemFree, IBindCtx, IClassFactory, IClassFactory_Impl,
};
use windows::Win32::System::LibraryLoader::GetModuleFileNameW;
use windows::Win32::System::SystemServices::DLL_PROCESS_ATTACH;
use windows::Win32::UI::Shell::{
    IEnumExplorerCommand, IExplorerCommand, IExplorerCommand_Impl, IShellItemArray,
    SIGDN_FILESYSPATH,
};
use windows::core::{GUID, IUnknown, PWSTR, Result, implement};
use windows_core::{BOOL, Interface, Ref};

// Reuses the v1 CLSID so enabling shell integration in v3 seamlessly replaces a legacy registration.
const CLSID_NIUMADEV_OPEN: GUID = GUID::from_u128(0xF1D94FEB_1AA5_4B27_9440_C3BC16247C61);

const APP_EXE_NAME: &str = "NiuMaDev.exe";
const MENU_TITLE: &str = "Open in NiuMaDev";

// Written from DllMain and read across arbitrary COM threads, so an atomic avoids unsynchronized
// mutable global state.
static DLL_INSTANCE: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());

/// Combined LockServer count and live COM object count.
///
/// `DllCanUnloadNow` must keep returning `S_FALSE` while any command or factory object is alive,
/// preventing Explorer from unloading the DLL underneath an active vtable.
static DLL_REF_COUNT: AtomicU32 = AtomicU32::new(0);

fn dll_add_ref() {
    DLL_REF_COUNT.fetch_add(1, Ordering::Relaxed);
}

fn dll_release() {
    DLL_REF_COUNT.fetch_sub(1, Ordering::Relaxed);
}

pub fn dll_main(instance: *mut c_void, reason: u32) -> bool {
    if reason == DLL_PROCESS_ATTACH {
        DLL_INSTANCE.store(instance, Ordering::Relaxed);
    }

    true
}

fn exe_path() -> String {
    dll_path()
        .and_then(|path| path.parent().map(|dir| dir.join(APP_EXE_NAME)))
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|| APP_EXE_NAME.to_string())
}

fn dll_path() -> Option<PathBuf> {
    let mut buf = [0u16; 32768];

    let instance = HINSTANCE(DLL_INSTANCE.load(Ordering::Relaxed));

    // SAFETY: `instance` holds the module handle captured in `DllMain` and `buf` is a writable
    // UTF-16 buffer whose length is passed to `GetModuleFileNameW`.
    let len = unsafe { GetModuleFileNameW(Some(instance.into()), &mut buf) };

    (len > 0).then(|| String::from_utf16_lossy(&buf[..len as usize]).into())
}

fn alloc_co_task_str(text: &str) -> PWSTR {
    let wide: Vec<u16> = text.encode_utf16().chain(once(0)).collect();
    let byte_len = wide.len() * size_of::<u16>();

    // SAFETY: `CoTaskMemAlloc` returns either null or a writable allocation of `byte_len` bytes,
    // which matches the source UTF-16 slice length.
    unsafe {
        let ptr = CoTaskMemAlloc(byte_len).cast::<u16>();

        if !ptr.is_null() {
            ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
        }

        PWSTR(ptr)
    }
}

fn folder_path(items: Option<&IShellItemArray>) -> Result<Option<String>> {
    let Some(items) = items else {
        return Ok(None);
    };

    // SAFETY: `items` is a valid COM interface reference supplied by Explorer for this call.
    unsafe {
        if items.GetCount()? == 0 {
            return Ok(None);
        }

        let item = items.GetItemAt(0)?;
        let name = item.GetDisplayName(SIGDN_FILESYSPATH)?;

        // Convert before freeing, and always free before propagating errors to avoid leaking
        // CoTaskMem memory on invalid UTF-16.
        let path = name.to_string();

        CoTaskMemFree(Some(name.0.cast()));

        Ok(Some(path?))
    }
}

#[implement(IExplorerCommand)]
struct NiuMaDevOpenCommand;

impl NiuMaDevOpenCommand {
    fn new() -> Self {
        dll_add_ref();

        Self
    }
}

impl Drop for NiuMaDevOpenCommand {
    fn drop(&mut self) {
        dll_release();
    }
}

impl IExplorerCommand_Impl for NiuMaDevOpenCommand_Impl {
    fn GetTitle(&self, _items: Ref<'_, IShellItemArray>) -> Result<PWSTR> {
        Ok(alloc_co_task_str(MENU_TITLE))
    }

    fn GetIcon(&self, _items: Ref<'_, IShellItemArray>) -> Result<PWSTR> {
        let icon = format!("{},0", exe_path());

        Ok(alloc_co_task_str(&icon))
    }

    fn GetToolTip(&self, _items: Ref<'_, IShellItemArray>) -> Result<PWSTR> {
        Ok(PWSTR::null())
    }

    fn GetCanonicalName(&self) -> Result<GUID> {
        Ok(CLSID_NIUMADEV_OPEN)
    }

    fn GetState(&self, _items: Ref<'_, IShellItemArray>, _ok_to_be_slow: BOOL) -> Result<u32> {
        Ok(0x0)
    }

    fn Invoke(&self, items: Ref<'_, IShellItemArray>, _bind_ctx: Ref<'_, IBindCtx>) -> Result<()> {
        let exe = exe_path();
        let folder = folder_path(items.as_ref())?;

        let uri = match folder.as_deref().filter(|path| !path.is_empty()) {
            Some(path) => format!(
                "nmd://action/open?path={}",
                utf8_percent_encode(path, NON_ALPHANUMERIC)
            ),
            None => "nmd://action/activate".to_string(),
        };

        Command::new(&exe).arg(&uri).spawn()?;

        Ok(())
    }

    fn GetFlags(&self) -> Result<u32> {
        Ok(0)
    }

    fn EnumSubCommands(&self) -> Result<IEnumExplorerCommand> {
        Err(E_NOINTERFACE.into())
    }
}

#[implement(IClassFactory)]
struct NiuMaDevClassFactory;

impl NiuMaDevClassFactory {
    fn new() -> Self {
        dll_add_ref();

        Self
    }
}

impl Drop for NiuMaDevClassFactory {
    fn drop(&mut self) {
        dll_release();
    }
}

impl IClassFactory_Impl for NiuMaDevClassFactory_Impl {
    fn CreateInstance(
        &self,
        punkouter: Ref<'_, IUnknown>,
        riid: *const GUID,
        ppvobject: *mut *mut c_void,
    ) -> Result<()> {
        if ppvobject.is_null() || riid.is_null() {
            return Err(E_POINTER.into());
        }

        if !punkouter.is_null() {
            return Err(CLASS_E_NOAGGREGATION.into());
        }

        // SAFETY: `riid` and `ppvobject` are non-null COM out/in pointers checked above.
        unsafe {
            *ppvobject = ptr::null_mut();

            let cmd: IExplorerCommand = NiuMaDevOpenCommand::new().into();
            let obj: IUnknown = cmd.cast()?;

            obj.query(&*riid, ppvobject).ok()
        }
    }

    fn LockServer(&self, flock: BOOL) -> Result<()> {
        if flock.as_bool() {
            DLL_REF_COUNT.fetch_add(1, Ordering::Relaxed);
        } else {
            // Saturating decrement prevents an unbalanced unlock from wrapping to u32::MAX and
            // pinning the DLL in Explorer forever.
            let _ = DLL_REF_COUNT.try_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                count.checked_sub(1)
            });
        }

        Ok(())
    }
}

/// # Safety
///
/// COM entry point: `rclsid` and `riid` must point to valid GUIDs and `ppv` must point to a
/// writable interface-pointer slot. Null pointers are rejected before any dereference.
pub unsafe fn dll_get_class_object(
    rclsid: *const c_void,
    riid: *const c_void,
    ppv: *mut *mut c_void,
) -> i32 {
    if rclsid.is_null() || riid.is_null() || ppv.is_null() {
        return E_NOINTERFACE.0;
    }

    // SAFETY: all three pointers are validated non-null above and follow the COM ABI.
    unsafe {
        *ppv = ptr::null_mut();

        let clsid = *rclsid.cast::<GUID>();

        if clsid != CLSID_NIUMADEV_OPEN {
            return CLASS_E_CLASSNOTAVAILABLE.0;
        }

        let factory: IClassFactory = NiuMaDevClassFactory::new().into();

        factory.query(&*riid.cast::<GUID>(), ppv).0
    }
}

pub fn dll_can_unload_now() -> i32 {
    if DLL_REF_COUNT.load(Ordering::Relaxed) == 0 {
        S_OK.0
    } else {
        S_FALSE.0
    }
}
