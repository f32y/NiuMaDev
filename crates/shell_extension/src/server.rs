#![allow(non_snake_case)]

use std::ffi::c_void;
use std::iter::once;
use std::mem::size_of;
use std::os::windows::process::CommandExt as _;
use std::path::PathBuf;
use std::process::Command;
use std::ptr;
use std::sync::atomic::{AtomicPtr, AtomicU32, Ordering};

use parking_lot::Mutex;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use windows::Win32::Foundation::{
    CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, E_FAIL, E_NOINTERFACE, E_POINTER, HINSTANCE,
    POINT, S_FALSE, S_OK,
};
use windows::Win32::System::Com::{
    CoTaskMemAlloc, CoTaskMemFree, IBindCtx, IClassFactory, IClassFactory_Impl, IServiceProvider,
};
use windows::Win32::System::LibraryLoader::GetModuleFileNameW;
use windows::Win32::System::Ole::{IObjectWithSite, IObjectWithSite_Impl};
use windows::Win32::System::SystemServices::DLL_PROCESS_ATTACH;
use windows::Win32::System::Threading::CREATE_NO_WINDOW;
use windows::Win32::UI::Shell::{
    IEnumExplorerCommand, IExecuteCommand, IExecuteCommand_Impl, IExplorerCommand,
    IExplorerCommand_Impl, IFolderView, ILFree, IObjectWithSelection, IObjectWithSelection_Impl,
    IPersistFolder2, IShellBrowser, IShellItem, IShellItemArray, IShellView, SHGetNameFromIDList,
    SID_STopLevelBrowser, SIGDN_FILESYSPATH,
};
use windows::core::{GUID, IUnknown, PCWSTR, PWSTR, Result, implement};
use windows_core::{AgileReference, BOOL, Interface, Ref};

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
    DLL_REF_COUNT.fetch_sub(1, Ordering::Release);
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

fn shell_item_path(item: &IShellItem) -> Option<String> {
    // SAFETY: `item` is a valid COM interface reference; `GetDisplayName` allocates a
    // CoTaskMem-owned UTF-16 string that we always free after converting.
    unsafe {
        let name = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let path = name.to_string().ok();

        CoTaskMemFree(Some(name.0.cast()));

        path.filter(|value| !value.is_empty())
    }
}

fn persist_folder_path(folder: &IPersistFolder2) -> Option<String> {
    // SAFETY: `GetCurFolder` returns an ITEMIDLIST owned by the caller (freed with `ILFree`),
    // and `SHGetNameFromIDList` returns a CoTaskMem string freed with `CoTaskMemFree`.
    unsafe {
        let pidl = folder.GetCurFolder().ok()?;

        if pidl.is_null() {
            return None;
        }

        let name = SHGetNameFromIDList(pidl, SIGDN_FILESYSPATH).ok();

        ILFree(Some(pidl));

        let name = name?;
        let path = name.to_string().ok();

        CoTaskMemFree(Some(name.0.cast()));

        path.filter(|value| !value.is_empty())
    }
}

fn folder_view_path(view: &IFolderView) -> Option<String> {
    // SAFETY: `view` is a valid `IFolderView` COM pointer.
    unsafe {
        if let Ok(item) = view.GetFolder::<IShellItem>()
            && let Some(path) = shell_item_path(&item)
        {
            return Some(path);
        }

        if let Ok(persist) = view.GetFolder::<IPersistFolder2>() {
            return persist_folder_path(&persist);
        }
    }

    None
}

fn folder_path_from_items(items: Option<&IShellItemArray>) -> Option<String> {
    let items = items?;

    // SAFETY: `items` is a valid COM interface reference supplied by the host shell for this call.
    unsafe {
        if items.GetCount().ok()? == 0 {
            return None;
        }

        let item = items.GetItemAt(0).ok()?;

        shell_item_path(&item)
    }
}

fn shell_browser_path(browser: &IShellBrowser) -> Option<String> {
    // SAFETY: `browser` is a valid `IShellBrowser` COM pointer.
    let shell_view = unsafe { browser.QueryActiveShellView().ok()? };

    let folder_view = shell_view.cast::<IFolderView>().ok()?;

    folder_view_path(&folder_view)
}

fn folder_path_from_site(site: Option<&IUnknown>) -> Option<String> {
    let site = site?;

    if let Ok(sp) = site.cast::<IServiceProvider>() {
        // SAFETY: `sp` is a valid `IServiceProvider` obtained via `QueryInterface` on `site`.
        unsafe {
            if let Ok(browser) = sp.QueryService::<IShellBrowser>(&SID_STopLevelBrowser)
                && let Some(path) = shell_browser_path(&browser)
            {
                return Some(path);
            }

            if let Ok(folder_view) = sp.QueryService::<IFolderView>(&IFolderView::IID)
                && let Some(path) = folder_view_path(&folder_view)
            {
                return Some(path);
            }

            if let Ok(browser) = sp.QueryService::<IShellBrowser>(&IShellBrowser::IID)
                && let Some(path) = shell_browser_path(&browser)
            {
                return Some(path);
            }

            if let Ok(item) = sp.QueryService::<IShellItem>(&IShellItem::IID)
                && let Some(path) = shell_item_path(&item)
            {
                return Some(path);
            }

            if let Ok(persist) = sp.QueryService::<IPersistFolder2>(&IPersistFolder2::IID)
                && let Some(path) = persist_folder_path(&persist)
            {
                return Some(path);
            }

            if let Ok(items) = sp.QueryService::<IShellItemArray>(&IShellItemArray::IID)
                && let Some(path) = folder_path_from_items(Some(&items))
            {
                return Some(path);
            }
        }
    }

    if let Ok(browser) = site.cast::<IShellBrowser>()
        && let Some(path) = shell_browser_path(&browser)
    {
        return Some(path);
    }

    if let Ok(shell_view) = site.cast::<IShellView>()
        && let Ok(folder_view) = shell_view.cast::<IFolderView>()
        && let Some(path) = folder_view_path(&folder_view)
    {
        return Some(path);
    }

    if let Ok(folder_view) = site.cast::<IFolderView>()
        && let Some(path) = folder_view_path(&folder_view)
    {
        return Some(path);
    }

    if let Ok(item) = site.cast::<IShellItem>()
        && let Some(path) = shell_item_path(&item)
    {
        return Some(path);
    }

    if let Ok(persist) = site.cast::<IPersistFolder2>()
        && let Some(path) = persist_folder_path(&persist)
    {
        return Some(path);
    }

    if let Ok(items) = site.cast::<IShellItemArray>() {
        return folder_path_from_items(Some(&items));
    }

    None
}

fn launch_for_folder(folder: Option<&str>) -> Result<()> {
    let exe = exe_path();

    let uri = match folder.filter(|path| !path.is_empty()) {
        Some(path) => format!(
            "nmd://action/open?path={}",
            utf8_percent_encode(path, NON_ALPHANUMERIC)
        ),
        None => "nmd://action/activate".to_string(),
    };

    Command::new(&exe)
        .arg(&uri)
        .creation_flags(CREATE_NO_WINDOW.0)
        .spawn()?;

    Ok(())
}

#[implement(
    IExplorerCommand,
    IObjectWithSite,
    IExecuteCommand,
    IObjectWithSelection
)]
struct NiuMaDevOpenCommand {
    site: Mutex<Option<AgileReference<IUnknown>>>,
    selection: Mutex<Option<AgileReference<IShellItemArray>>>,
    directory: Mutex<Option<String>>,
}

impl NiuMaDevOpenCommand {
    fn new() -> Self {
        dll_add_ref();

        Self {
            site: Mutex::new(None),
            selection: Mutex::new(None),
            directory: Mutex::new(None),
        }
    }

    fn current_site(&self) -> Option<IUnknown> {
        self.site
            .lock()
            .as_ref()
            .and_then(|site| site.resolve().ok())
    }

    fn current_selection(&self) -> Option<IShellItemArray> {
        self.selection
            .lock()
            .as_ref()
            .and_then(|selection| selection.resolve().ok())
    }

    fn current_directory(&self) -> Option<String> {
        self.directory.lock().clone()
    }
}

impl Drop for NiuMaDevOpenCommand {
    fn drop(&mut self) {
        dll_release();
    }
}

impl IObjectWithSite_Impl for NiuMaDevOpenCommand_Impl {
    fn SetSite(&self, punksite: Ref<'_, IUnknown>) -> Result<()> {
        *self.site.lock() = punksite.as_ref().map(AgileReference::new).transpose()?;

        Ok(())
    }

    fn GetSite(&self, riid: *const GUID, ppvsite: *mut *mut c_void) -> Result<()> {
        if riid.is_null() || ppvsite.is_null() {
            return Err(E_POINTER.into());
        }

        // SAFETY: `riid` and `ppvsite` are validated non-null COM pointers.
        unsafe {
            *ppvsite = ptr::null_mut();

            let Some(site) = self.current_site() else {
                return Err(E_FAIL.into());
            };

            site.query(&*riid, ppvsite).ok()
        }
    }
}

impl IObjectWithSelection_Impl for NiuMaDevOpenCommand_Impl {
    fn SetSelection(&self, psia: Ref<'_, IShellItemArray>) -> Result<()> {
        *self.selection.lock() = psia.as_ref().map(AgileReference::new).transpose()?;

        Ok(())
    }

    fn GetSelection(&self, riid: *const GUID, ppv: *mut *mut c_void) -> Result<()> {
        if riid.is_null() || ppv.is_null() {
            return Err(E_POINTER.into());
        }

        // SAFETY: `riid` and `ppv` are validated non-null COM pointers.
        unsafe {
            *ppv = ptr::null_mut();

            let Some(selection) = self.current_selection() else {
                return Err(E_FAIL.into());
            };

            selection.query(&*riid, ppv).ok()
        }
    }
}

impl IExecuteCommand_Impl for NiuMaDevOpenCommand_Impl {
    fn SetKeyState(&self, _grfkeystate: u32) -> Result<()> {
        Ok(())
    }

    fn SetParameters(&self, _pszparameters: &PCWSTR) -> Result<()> {
        Ok(())
    }

    fn SetPosition(&self, _pt: &POINT) -> Result<()> {
        Ok(())
    }

    fn SetShowWindow(&self, _nshow: i32) -> Result<()> {
        Ok(())
    }

    fn SetNoShowUI(&self, _fnoshowui: BOOL) -> Result<()> {
        Ok(())
    }

    fn SetDirectory(&self, pszdirectory: &PCWSTR) -> Result<()> {
        let dir = if pszdirectory.is_null() {
            None
        } else {
            // SAFETY: `pszdirectory` is a non-null NUL-terminated UTF-16 string passed by the shell.
            unsafe { pszdirectory.to_string().ok() }.filter(|value| !value.is_empty())
        };

        *self.directory.lock() = dir;

        Ok(())
    }

    fn Execute(&self) -> Result<()> {
        let selection = self.current_selection();
        let site = self.current_site();

        // Prefer the selected folder (`Directory` verb) before falling back to `SetDirectory` or
        // `IObjectWithSite` (`Directory\Background` verb).
        let folder = folder_path_from_items(selection.as_ref())
            .or_else(|| self.current_directory())
            .or_else(|| folder_path_from_site(site.as_ref()));

        launch_for_folder(folder.as_deref())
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
        let site = self.current_site();

        let folder = folder_path_from_items(items.as_ref())
            .or_else(|| folder_path_from_site(site.as_ref()))
            .or_else(|| self.current_directory());

        launch_for_folder(folder.as_deref())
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
            let _ = DLL_REF_COUNT.try_update(Ordering::Release, Ordering::Relaxed, |count| {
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
    if DLL_REF_COUNT.load(Ordering::Acquire) == 0 {
        S_OK.0
    } else {
        S_FALSE.0
    }
}
