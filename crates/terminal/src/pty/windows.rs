pub use nmd_platform::ProcessTree;

use std::collections::BTreeMap;
use std::ffi::{self, OsStr, OsString};
use std::future::Future;
use std::io::{Error, ErrorKind, Result};
use std::iter::{self, once};
use std::os::windows::ffi::OsStrExt as _;
use std::os::windows::io::{AsRawHandle, FromRawHandle, IntoRawHandle, OwnedHandle};
use std::path::Path;
use std::pin::Pin;
use std::sync::OnceLock;
use std::task::{Context, Poll, ready};
use std::time::Duration;
use std::{env, mem, ptr};

use gpui_tokio::{BlockingHandle, spawn_blocking};
use nmd_platform::KillOnCloseJob;
use nmd_platform::login_env::set_env_key;
use tokio::runtime::Handle as TokioHandle;
use tokio::time::timeout;
use tracing::{info, warn};
use windows_sys::Win32::Foundation::{HANDLE, S_OK};
use windows_sys::Win32::System::Console::{COORD, HPCON};
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows_sys::Win32::System::Threading::{
    CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList,
    EXTENDED_STARTUPINFO_PRESENT, InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
    PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_INFORMATION, ResumeThread, STARTF_USESTDHANDLES,
    STARTUPINFOEXW, STARTUPINFOW, TerminateProcess, UpdateProcThreadAttribute,
};
use windows_sys::core::HRESULT;
use windows_sys::{s, w};

use crate::pty::windows_child::ChildExitWatcher;
use crate::pty::windows_pipes::{ConinPipe, ConoutPipe, conin_pair, conout_pair};
use crate::pty::{AsyncPty, PtySize, PtySpawnOptions};

const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
const DEFAULT_SHELL: &str = "powershell.exe";
const TERM_PROGRAM_NAME: &str = "NiuMaDev";

type CreatePseudoConsoleFn =
    unsafe extern "system" fn(COORD, HANDLE, HANDLE, u32, *mut HPCON) -> HRESULT;

type ResizePseudoConsoleFn = unsafe extern "system" fn(HPCON, COORD) -> HRESULT;

type ClosePseudoConsoleFn = unsafe extern "system" fn(HPCON);

struct ConptyApi {
    create: CreatePseudoConsoleFn,
    resize: ResizePseudoConsoleFn,
    close: ClosePseudoConsoleFn,
}

impl ConptyApi {
    fn get() -> Result<&'static Self> {
        static API: OnceLock<Option<ConptyApi>> = OnceLock::new();

        API.get_or_init(|| Self::new().ok())
            .as_ref()
            .ok_or_else(|| {
                Error::new(
                    ErrorKind::NotFound,
                    "bundled ConPTY failed to load: conpty.dll and OpenConsole.exe must be \
                 available beside the executable; system ConPTY is not supported",
                )
            })
    }

    fn new() -> Result<Self> {
        let api = Self::load_conpty().ok_or_else(|| {
            Error::new(
                ErrorKind::NotFound,
                "bundled ConPTY failed to load: conpty.dll and OpenConsole.exe must be \
                 available beside the executable; system ConPTY is not supported",
            )
        })?;

        info!("using bundled conpty.dll for Windows pseudoconsole");

        Ok(api)
    }

    fn load_conpty() -> Option<Self> {
        type LoadedFn = unsafe extern "system" fn() -> isize;

        unsafe {
            // Resolve beside the executable first to avoid DLL search hijacking,
            // then fall back to standard search paths so `cargo test` finds OUT_DIR.
            let mut hmodule = env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(Path::to_path_buf))
                .and_then(|dir| {
                    for dll in ["conpty.dll", "OpenConsoleProxy.dll"] {
                        let candidate = dir.join(dll);

                        if candidate.is_file() {
                            let wide = win32_string(candidate.as_os_str());
                            let loaded = LoadLibraryW(wide.as_ptr());
                            if !loaded.is_null() {
                                return Some(loaded);
                            }
                        }
                    }

                    None
                })
                .unwrap_or(ptr::null_mut());

            if hmodule.is_null() {
                hmodule = LoadLibraryW(w!("conpty.dll"));
            }
            if hmodule.is_null() {
                hmodule = LoadLibraryW(w!("OpenConsoleProxy.dll"));
            }
            if hmodule.is_null() {
                return None;
            }

            let create_fn = GetProcAddress(hmodule, s!("ConptyCreatePseudoConsole"))
                .or_else(|| GetProcAddress(hmodule, s!("CreatePseudoConsole")))?;
            let resize_fn = GetProcAddress(hmodule, s!("ConptyResizePseudoConsole"))
                .or_else(|| GetProcAddress(hmodule, s!("ResizePseudoConsole")))?;
            let close_fn = GetProcAddress(hmodule, s!("ConptyClosePseudoConsole"))
                .or_else(|| GetProcAddress(hmodule, s!("ClosePseudoConsole")))?;

            Some(Self {
                create: mem::transmute::<LoadedFn, CreatePseudoConsoleFn>(create_fn),
                resize: mem::transmute::<LoadedFn, ResizePseudoConsoleFn>(resize_fn),
                close: mem::transmute::<LoadedFn, ClosePseudoConsoleFn>(close_fn),
            })
        }
    }
}

struct Conpty {
    handle: HPCON,
    api: &'static ConptyApi,
    job: Option<KillOnCloseJob>,
    runtime: TokioHandle,
}

unsafe impl Send for Conpty {}

impl Conpty {
    fn begin_close(&mut self) -> impl Future<Output = ()> + Send + use<> {
        let handle = mem::replace(&mut self.handle, 0);
        let close = self.api.close;
        let job = self.job.take();

        async move {
            // Run ClosePseudoConsole on the blocking pool with a bounded timeout,
            // then drop the job object so stuck descendants cannot hang teardown.
            let closing = spawn_blocking(move || unsafe { close(handle) });
            if timeout(CLOSE_TIMEOUT, closing).await.is_err() {
                warn!("conpty close timed out; terminating remaining job processes");
            }
            drop(job);
        }
    }

    fn process_tree(&self) -> Option<ProcessTree> {
        self.job.as_ref().map(KillOnCloseJob::process_tree)
    }

    fn set_winsize(&mut self, size: PtySize) {
        let coord = COORD {
            X: size.cols.max(1) as i16,
            Y: size.rows.max(1) as i16,
        };
        let result = unsafe { (self.api.resize)(self.handle, coord) };

        if result != S_OK {
            warn!("ResizePseudoConsole failed: HRESULT {result:#010x}");
        }
    }
}

impl Drop for Conpty {
    fn drop(&mut self) {
        if self.handle != 0 {
            let fut = self.begin_close();
            self.runtime.spawn(fut);
        }
    }
}

enum Console {
    Owned(Conpty),
    Resizing(BlockingHandle<Conpty>),
    Closing(Pin<Box<dyn Future<Output = ()> + Send>>),
    Closed,
}

/// Windows ConPTY session backed by overlapped named pipes and a Job Object.
pub struct WindowsPty {
    // Declared first so Drop starts closing ConPTY before closing pipes.
    console: Console,
    conout: ConoutPipe,
    conin: ConinPipe,
    child_watcher: ChildExitWatcher,
}

impl WindowsPty {
    fn poll_resize_completion(&mut self, cx: &mut Context<'_>) -> Poll<Result<()>> {
        let Console::Resizing(task) = &mut self.console else {
            return Poll::Ready(Ok(()));
        };

        match ready!(Pin::new(task).poll(cx)) {
            Ok(backend) => {
                self.console = Console::Owned(backend);
                Poll::Ready(Ok(()))
            }
            Err(error) => {
                self.console = Console::Closed;
                Poll::Ready(Err(Error::other(error)))
            }
        }
    }
}

impl AsyncPty for WindowsPty {
    fn poll_read(&mut self, cx: &mut Context<'_>, buf: &mut [u8]) -> Poll<Result<usize>> {
        self.conout.poll_read(cx, buf)
    }

    fn poll_write(&mut self, cx: &mut Context<'_>, buf: &[u8]) -> Poll<Result<usize>> {
        self.conin.poll_write(cx, buf)
    }

    fn poll_flush(&mut self, cx: &mut Context<'_>) -> Poll<Result<()>> {
        self.conin.poll_flush(cx)
    }

    fn poll_exit(&mut self, cx: &mut Context<'_>) -> Poll<Option<i32>> {
        self.child_watcher.poll_exit(cx)
    }

    fn poll_resize(&mut self, cx: &mut Context<'_>, size: PtySize) -> Poll<Result<()>> {
        match mem::replace(&mut self.console, Console::Closed) {
            Console::Owned(mut backend) => {
                // Move ownership to a blocking task so output pipes keep draining
                // while ResizePseudoConsole communicates with OpenConsole.exe.
                self.console = Console::Resizing(spawn_blocking(move || {
                    backend.set_winsize(size);
                    backend
                }));
            }
            Console::Resizing(task) => self.console = Console::Resizing(task),
            closed => {
                self.console = closed;
                return Poll::Ready(Err(Error::other("console is closed")));
            }
        }

        self.poll_resize_completion(cx)
    }

    fn poll_shutdown(&mut self, cx: &mut Context<'_>) -> Poll<Result<()>> {
        ready!(self.poll_resize_completion(cx))?;
        self.console = match mem::replace(&mut self.console, Console::Closed) {
            Console::Owned(mut backend) => Console::Closing(Box::pin(backend.begin_close())),
            other => other,
        };

        if let Console::Closing(closing) = &mut self.console {
            ready!(closing.as_mut().poll(cx));

            self.console = Console::Closed;
        }

        Poll::Ready(Ok(()))
    }

    fn process_tree(&self) -> Option<ProcessTree> {
        match &self.console {
            Console::Owned(backend) => backend.process_tree(),
            Console::Resizing(_) | Console::Closing(_) | Console::Closed => None,
        }
    }
}

pub(crate) fn default_shell() -> String {
    DEFAULT_SHELL.to_string()
}

/// Owns an initialized `PROC_THREAD_ATTRIBUTE_LIST` buffer and releases kernel resources on drop.
struct ProcThreadAttributeList {
    _storage: Box<[u8]>,
    ptr: LPPROC_THREAD_ATTRIBUTE_LIST,
}

impl ProcThreadAttributeList {
    fn new(attribute_count: u32) -> Result<Self> {
        let mut attr_size: usize = 0;

        unsafe {
            if InitializeProcThreadAttributeList(
                ptr::null_mut(),
                attribute_count,
                0,
                &mut attr_size as *mut usize,
            ) > 0
            {
                return Err(Error::last_os_error());
            }
        }

        let mut storage: Box<[u8]> = vec![0; attr_size].into_boxed_slice();
        #[allow(clippy::cast_ptr_alignment)]
        let raw_ptr: LPPROC_THREAD_ATTRIBUTE_LIST = storage.as_mut_ptr().cast();

        let ok = unsafe {
            InitializeProcThreadAttributeList(
                raw_ptr,
                attribute_count,
                0,
                &mut attr_size as *mut usize,
            )
        };

        if ok == 0 {
            return Err(Error::last_os_error());
        }

        Ok(Self {
            _storage: storage,
            ptr: raw_ptr,
        })
    }

    fn as_mut_ptr(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.ptr
    }
}

impl Drop for ProcThreadAttributeList {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` was initialized by `InitializeProcThreadAttributeList` and remains
        // backed by `_storage` until after `Drop::drop` finishes.
        unsafe { DeleteProcThreadAttributeList(self.ptr) };
    }
}

pub(crate) fn spawn_managed_pty(options: &PtySpawnOptions) -> Result<WindowsPty> {
    let runtime = TokioHandle::try_current()
        .map_err(|_| Error::other("spawn_pty must be called inside a Tokio runtime context"))?;
    let api = ConptyApi::get()?;
    let job = KillOnCloseJob::new()?;
    let (conout, conout_pty_handle) = conout_pair()?;
    let (conin_pty_handle, conin) = conin_pair()?;
    let coord = COORD {
        X: options.size.cols.max(1) as i16,
        Y: options.size.rows.max(1) as i16,
    };
    let mut pty_handle: HPCON = 0;

    let result = unsafe {
        (api.create)(
            coord,
            conin_pty_handle.as_raw_handle() as HANDLE,
            conout_pty_handle.as_raw_handle() as HANDLE,
            0,
            &mut pty_handle as *mut _,
        )
    };

    // Drop our peer pipe handles immediately so EOF reaches conout once the host exits.
    drop(conin_pty_handle);
    drop(conout_pty_handle);

    if result != S_OK {
        return Err(Error::other(format!(
            "CreatePseudoConsole failed: HRESULT {result:#010x}"
        )));
    }

    let conpty = Conpty {
        handle: pty_handle,
        api,
        job: Some(job),
        runtime,
    };

    let mut startup_info_ex: STARTUPINFOEXW = unsafe { mem::zeroed() };

    // A null lpTitle defaults to the executable path, which PowerShell can
    // restore via OSC 0. An empty title lets the tab fall back to its profile.
    let mut title = win32_string(options.starting_title.as_deref().unwrap_or_default());
    startup_info_ex.StartupInfo.lpTitle = title.as_mut_ptr();
    startup_info_ex.StartupInfo.cb = mem::size_of::<STARTUPINFOEXW>() as u32;
    startup_info_ex.StartupInfo.dwFlags |= STARTF_USESTDHANDLES;
    let mut attr_list = ProcThreadAttributeList::new(1)?;
    startup_info_ex.lpAttributeList = attr_list.as_mut_ptr();

    unsafe {
        if UpdateProcThreadAttribute(
            startup_info_ex.lpAttributeList,
            0,
            PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
            pty_handle as *mut ffi::c_void,
            mem::size_of::<HPCON>(),
            ptr::null_mut(),
            ptr::null_mut(),
        ) == 0
        {
            return Err(Error::last_os_error());
        }
    }

    let mut cmdline = win32_string(&command_line(&options.shell, &options.args));
    let cwd = options.cwd.as_deref().map(win32_string);
    let mut environment = build_environment_block(&options.env);
    let mut proc_info: PROCESS_INFORMATION = unsafe { mem::zeroed() };

    unsafe {
        let ok = CreateProcessW(
            ptr::null(),
            cmdline.as_mut_ptr(),
            ptr::null_mut(),
            ptr::null_mut(),
            0,
            EXTENDED_STARTUPINFO_PRESENT | CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT,
            environment.as_mut_ptr().cast(),
            cwd.as_ref().map_or(ptr::null(), |value| value.as_ptr()),
            &mut startup_info_ex.StartupInfo as *mut STARTUPINFOW,
            &mut proc_info as *mut PROCESS_INFORMATION,
        );

        if ok == 0 {
            return Err(Error::last_os_error());
        }
    }

    let process = unsafe { OwnedHandle::from_raw_handle(proc_info.hProcess) };
    let primary_thread = unsafe { OwnedHandle::from_raw_handle(proc_info.hThread) };

    // Assign the suspended child to the Job Object before resuming it so
    // descendants cannot escape containment.
    let started = conpty
        .job
        .as_ref()
        .map_or(Ok(()), |job| unsafe {
            job.assign_handle(process.as_raw_handle())
        })
        .and_then(|()| {
            if unsafe { ResumeThread(primary_thread.as_raw_handle()) } == u32::MAX {
                Err(Error::last_os_error())
            } else {
                Ok(())
            }
        });

    if let Err(error) = started {
        unsafe { TerminateProcess(process.as_raw_handle(), 1) };
        return Err(error);
    }

    drop(primary_thread);
    let child_watcher = ChildExitWatcher::new(process.into_raw_handle())?;

    Ok(WindowsPty {
        console: Console::Owned(conpty),
        conout,
        conin,
        child_watcher,
    })
}

fn build_environment_block(overrides: &[(String, String)]) -> Vec<u16> {
    let mut env_map = BTreeMap::new();
    let mut non_utf8_entries = Vec::new();

    for (key, value) in env::vars_os() {
        match (key.into_string(), value.into_string()) {
            (Ok(k), Ok(v)) => set_env_key(&mut env_map, k, v),
            (Ok(k), Err(v)) => non_utf8_entries.push((OsString::from(k), v)),
            (Err(k), Ok(v)) => non_utf8_entries.push((k, OsString::from(v))),
            (Err(k), Err(v)) => non_utf8_entries.push((k, v)),
        }
    }

    set_env_key(&mut env_map, "COLORTERM", "truecolor");
    set_env_key(&mut env_map, "TERM_PROGRAM", TERM_PROGRAM_NAME);
    let mut term_features = env::var("TERM_FEATURES").unwrap_or_default();

    if !term_features.contains('P') {
        term_features.push('P');
    }

    set_env_key(&mut env_map, "TERM_FEATURES", term_features);

    for (key, value) in overrides {
        set_env_key(&mut env_map, key.as_str(), value.as_str());
    }

    non_utf8_entries.retain(|(existing, _)| {
        let existing_lossy = existing.to_string_lossy();
        !env_map
            .keys()
            .any(|key| key.eq_ignore_ascii_case(&existing_lossy))
    });

    let mut values: Vec<(OsString, OsString)> = env_map
        .into_iter()
        .map(|(k, v)| (OsString::from(k), OsString::from(v)))
        .chain(non_utf8_entries)
        .collect();

    values.sort_by(|(left, _), (right, _)| {
        left.to_string_lossy()
            .to_lowercase()
            .cmp(&right.to_string_lossy().to_lowercase())
    });

    let mut block = Vec::new();

    for (key, value) in values {
        block.extend(key.encode_wide());
        block.push('=' as u16);
        block.extend(value.encode_wide());
        block.push(0);
    }

    block.push(0);

    block
}

fn command_line(shell: &str, args: &[String]) -> String {
    let shell = if shell.is_empty() {
        DEFAULT_SHELL
    } else {
        shell
    };

    if args.is_empty() {
        return if Path::new(shell).is_file() {
            quote_command_arg(shell)
        } else {
            shell.to_string()
        };
    }

    let mut out = quote_command_arg(shell);

    for arg in args {
        out.push(' ');
        out.push_str(&quote_command_arg(arg));
    }

    out
}

fn quote_command_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.chars().any(|ch| ch.is_whitespace() || ch == '"') {
        return arg.to_string();
    }

    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0;

    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                out.extend(iter::repeat_n('\\', backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            _ => {
                out.extend(iter::repeat_n('\\', backslashes));
                out.push(ch);
                backslashes = 0;
            }
        }
    }

    out.extend(iter::repeat_n('\\', backslashes * 2));
    out.push('"');

    out
}

pub(crate) fn win32_string<S: AsRef<OsStr> + ?Sized>(value: &S) -> Vec<u16> {
    OsStr::new(value).encode_wide().chain(once(0)).collect()
}
