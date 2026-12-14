use std::ffi::CStr;
#[cfg(not(target_os = "macos"))]
use std::fs;
use std::io::{self, Error, ErrorKind};
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child as ChildProcess, Command};
use std::sync::{Arc, Weak};
use std::task::{Context, Poll, ready};
use std::{env, ptr};

use nmd_platform::fs::is_executable_file;
use tokio::io::unix::AsyncFd;
use tokio::signal::unix::{Signal, SignalKind, signal};
use tracing::info;

use crate::pty::{AsyncPty, PtySize, PtySpawnOptions, home_directory};

const TERM_PROGRAM_NAME: &str = "NiuMaDev";

#[link(name = "util")]
unsafe extern "C" {
    fn openpty(
        main: *mut libc::c_int,
        child: *mut libc::c_int,
        name: *mut libc::c_char,
        termp: *const libc::termios,
        winsize: *const libc::winsize,
    ) -> libc::c_int;
}

struct ProcessGroup(libc::pid_t);

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        unsafe { libc::killpg(self.0, libc::SIGKILL) };
    }
}

struct KillOnCloseJob(Arc<ProcessGroup>);

impl KillOnCloseJob {
    fn attach_or_kill(child: &mut ChildProcess) -> io::Result<Self> {
        let pid = libc::pid_t::try_from(child.id())
            .map_err(|_| Error::other("child process id out of range"))?;

        Ok(Self(Arc::new(ProcessGroup(pid))))
    }

    fn process_tree(&self) -> ProcessTree {
        ProcessTree(Arc::downgrade(&self.0))
    }
}

/// Non-owning handle to the shell's Unix process group for counting children.
#[derive(Clone)]
pub struct ProcessTree(Weak<ProcessGroup>);

impl ProcessTree {
    pub fn process_count(&self) -> io::Result<usize> {
        self.0
            .upgrade()
            .map_or(Ok(0), |group| group_process_count(group.0))
    }

    pub fn pgid(&self) -> Option<u32> {
        self.0
            .upgrade()
            .and_then(|group| u32::try_from(group.0).ok())
    }
}

#[cfg(target_os = "macos")]
fn group_process_count(pgid: libc::pid_t) -> io::Result<usize> {
    use std::mem::{size_of, size_of_val};
    use std::os::raw::{c_int, c_void};

    unsafe extern "C" {
        fn proc_listpgrppids(pgrpid: c_int, buffer: *mut c_void, buffersize: c_int) -> c_int;
    }

    let mut pids: Vec<c_int> = vec![0; 32];

    loop {
        let bytes = c_int::try_from(size_of_val(pids.as_slice()))
            .map_err(|_| Error::other("process list exceeds native buffer limit"))?;

        let count = unsafe {
            *libc::__error() = 0;

            proc_listpgrppids(pgid, pids.as_mut_ptr().cast(), bytes)
        };

        let error = Error::last_os_error();

        if count < 0 || (count == 0 && error.raw_os_error() != Some(0)) {
            return Err(error);
        }

        let count = count as usize;

        if count < pids.len() {
            return Ok(count);
        }

        let next = pids
            .len()
            .checked_mul(2)
            .filter(|len| *len <= c_int::MAX as usize / size_of::<c_int>())
            .ok_or_else(|| Error::other("process list exceeds native buffer limit"))?;

        pids.resize(next, 0);
    }
}

#[cfg(not(target_os = "macos"))]
fn group_process_count(pgid: libc::pid_t) -> io::Result<usize> {
    let entries = fs::read_dir("/proc")?;

    Ok(entries
        .flatten()
        .filter(|entry| {
            let Ok(status) = fs::read_to_string(entry.path().join("stat")) else {
                return false;
            };

            let Some((_, after_comm)) = status.rsplit_once(')') else {
                return false;
            };

            after_comm
                .split_whitespace()
                .nth(2)
                .and_then(|field| field.parse::<libc::pid_t>().ok())
                == Some(pgid)
        })
        .count())
}

#[derive(Clone, Copy, Debug)]
enum ChildWaitStatus {
    Running,
    Exited(Option<i32>),
}

/// Unix PTY backed by a single owned `AsyncFd<OwnedFd>`, SIGCHLD watcher, and
/// process-group termination on drop.
pub struct UnixPty {
    master: AsyncFd<OwnedFd>,
    pid: libc::pid_t,
    _child_process: ChildProcess,
    child_status: ChildWaitStatus,
    child_signals: Signal,
    job: Option<KillOnCloseJob>,
}

impl UnixPty {
    fn try_wait_child(&mut self) -> io::Result<ChildWaitStatus> {
        if let ChildWaitStatus::Exited(code) = self.child_status {
            return Ok(ChildWaitStatus::Exited(code));
        }

        let mut status: libc::c_int = 0;

        let res = unsafe { libc::waitpid(self.pid, &mut status, libc::WNOHANG) };

        if res < 0 {
            let error = Error::last_os_error();

            if error.raw_os_error() == Some(libc::ECHILD) {
                self.child_status = ChildWaitStatus::Exited(None);

                return Ok(ChildWaitStatus::Exited(None));
            }

            return Err(error);
        }

        if res == 0 {
            return Ok(ChildWaitStatus::Running);
        }

        let exit_code = decode_wait_status(status);

        self.child_status = ChildWaitStatus::Exited(exit_code);

        Ok(ChildWaitStatus::Exited(exit_code))
    }

    fn set_winsize(&self, size: PtySize) -> io::Result<()> {
        let winsize = libc::winsize {
            ws_row: size.rows.max(1) as libc::c_ushort,
            ws_col: size.cols.max(1) as libc::c_ushort,
            ws_xpixel: size.pixel_width() as libc::c_ushort,
            ws_ypixel: size.pixel_height() as libc::c_ushort,
        };

        let res = unsafe {
            #[allow(clippy::cast_lossless)]
            libc::ioctl(
                self.master.as_raw_fd(),
                libc::TIOCSWINSZ as _,
                &winsize as *const libc::winsize,
            )
        };

        if res < 0 {
            Err(Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

impl AsyncPty for UnixPty {
    fn poll_read(&mut self, cx: &mut Context<'_>, buf: &mut [u8]) -> Poll<io::Result<usize>> {
        loop {
            let mut guard = ready!(self.master.poll_read_ready(cx))?;

            let fd = self.master.as_raw_fd();

            let result = guard.try_io(|_| {
                let count = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };

                if count >= 0 {
                    Ok(count as usize)
                } else {
                    let error = Error::last_os_error();

                    if error.raw_os_error() == Some(libc::EIO) {
                        Err(Error::from(ErrorKind::BrokenPipe))
                    } else {
                        Err(error)
                    }
                }
            });

            match result {
                Ok(Err(error)) if error.kind() == ErrorKind::Interrupted => continue,
                Ok(outcome) => return Poll::Ready(outcome),
                Err(_would_block) => continue,
            }
        }
    }

    fn poll_write(&mut self, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }

        loop {
            let mut guard = ready!(self.master.poll_write_ready(cx))?;

            let fd = self.master.as_raw_fd();

            let result = guard.try_io(|_| {
                let count = unsafe { libc::write(fd, buf.as_ptr().cast(), buf.len()) };

                if count >= 0 {
                    Ok(count as usize)
                } else {
                    Err(Error::last_os_error())
                }
            });

            match result {
                Ok(Err(error)) if error.kind() == ErrorKind::Interrupted => continue,
                Ok(outcome) => return Poll::Ready(outcome),
                Err(_would_block) => continue,
            }
        }
    }

    fn poll_exit(&mut self, cx: &mut Context<'_>) -> Poll<Option<i32>> {
        loop {
            match self.try_wait_child() {
                Ok(ChildWaitStatus::Exited(code)) => return Poll::Ready(code),
                Err(_) => return Poll::Ready(None),
                Ok(ChildWaitStatus::Running) => {}
            }

            if ready!(self.child_signals.poll_recv(cx)).is_none() {
                let code = match self.try_wait_child() {
                    Ok(ChildWaitStatus::Exited(code)) => code,
                    Ok(ChildWaitStatus::Running) | Err(_) => None,
                };

                return Poll::Ready(code);
            }
        }
    }

    fn poll_resize(&mut self, _cx: &mut Context<'_>, size: PtySize) -> Poll<io::Result<()>> {
        Poll::Ready(self.set_winsize(size))
    }

    fn process_tree(&self) -> Option<ProcessTree> {
        self.job.as_ref().map(KillOnCloseJob::process_tree)
    }
}

fn decode_wait_status(status: libc::c_int) -> Option<i32> {
    if libc::WIFEXITED(status) {
        Some(libc::WEXITSTATUS(status))
    } else if libc::WIFSIGNALED(status) {
        Some(128 + libc::WTERMSIG(status))
    } else {
        None
    }
}

struct ShellUser {
    user: String,
    home: String,
    shell: String,
}

impl ShellUser {
    fn from_env() -> io::Result<Self> {
        let user = env::var("USER").ok();
        let home = env::var("HOME").ok();
        let shell = env::var("SHELL").ok();

        if let (Some(user), Some(home), Some(shell)) = (user.clone(), home.clone(), shell.clone()) {
            return Ok(Self { user, home, shell });
        }

        let mut buf = [0u8; 4096];

        let pw = get_passwd_entry(&mut buf)?;

        Ok(Self {
            user: user.unwrap_or(pw.user),
            home: home.unwrap_or(pw.home),
            shell: shell.unwrap_or(pw.shell),
        })
    }
}

fn get_passwd_entry(buf: &mut [u8]) -> io::Result<ShellUser> {
    let mut entry = MaybeUninit::<libc::passwd>::uninit();
    let mut result: *mut libc::passwd = ptr::null_mut();

    let status = unsafe {
        libc::getpwuid_r(
            libc::getuid(),
            entry.as_mut_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len(),
            &mut result,
        )
    };

    if status != 0 || result.is_null() {
        return Err(Error::other("unable to resolve current user passwd entry"));
    }

    let entry = unsafe { entry.assume_init() };

    let read_cstr = |ptr: *const libc::c_char| -> String {
        if ptr.is_null() {
            String::new()
        } else {
            unsafe { CStr::from_ptr(ptr) }
                .to_string_lossy()
                .into_owned()
        }
    };

    Ok(ShellUser {
        user: read_cstr(entry.pw_name),
        home: read_cstr(entry.pw_dir),
        shell: read_cstr(entry.pw_shell),
    })
}

pub(crate) fn default_shell() -> String {
    ShellUser::from_env()
        .ok()
        .map(|user| user.shell)
        .filter(|shell| !shell.is_empty())
        .unwrap_or_else(|| "/bin/sh".to_string())
}

pub(crate) fn spawn_managed_pty(options: &PtySpawnOptions) -> io::Result<UnixPty> {
    let mut main_fd: libc::c_int = -1;
    let mut child_fd: libc::c_int = -1;

    let winsize = libc::winsize {
        ws_row: options.size.rows.max(1) as libc::c_ushort,
        ws_col: options.size.cols.max(1) as libc::c_ushort,
        ws_xpixel: options.size.pixel_width() as libc::c_ushort,
        ws_ypixel: options.size.pixel_height() as libc::c_ushort,
    };

    let mut term = create_termp();

    if options.bootstrap.is_some() {
        // Clear ECHO before queueing the bootstrap line so it never echoes to the user.
        term.c_lflag &= !libc::ECHO;
    }

    let res = unsafe {
        openpty(
            &mut main_fd,
            &mut child_fd,
            ptr::null_mut(),
            &term,
            &winsize,
        )
    };

    if res < 0 {
        return Err(Error::last_os_error());
    }

    let owned_main = unsafe { OwnedFd::from_raw_fd(main_fd) };

    let owned_child = unsafe { OwnedFd::from_raw_fd(child_fd) };

    if let Some(bootstrap) = options.bootstrap.as_deref() {
        queue_bootstrap(owned_main.as_raw_fd(), owned_child.as_raw_fd(), bootstrap)?;
    }

    let user = ShellUser::from_env().unwrap_or_else(|_| ShellUser {
        user: env::var("USER").unwrap_or_default(),
        home: env::var("HOME").unwrap_or_default(),
        shell: options.shell.clone(),
    });

    let shell_program = if options.shell.is_empty() {
        user.shell.as_str()
    } else {
        options.shell.as_str()
    };

    require_executable_shell(shell_program)?;

    info!(shell = shell_program, args = ?options.args, "spawning unix pty");

    let mut builder = build_shell_command(shell_program, &options.args, &user);

    let child_raw = owned_child.as_raw_fd();
    let main_raw = owned_main.as_raw_fd();

    builder.stdin(owned_child.try_clone()?);
    builder.stderr(owned_child.try_clone()?);
    builder.stdout(owned_child);

    if !user.user.is_empty() {
        builder.env("USER", &user.user);
    }

    if !user.home.is_empty() {
        builder.env("HOME", &user.home);
    }

    builder.env("TERM_PROGRAM", TERM_PROGRAM_NAME);
    builder.env("TERM", terminal_type());
    builder.env("COLORTERM", "truecolor");

    let mut term_features = env::var("TERM_FEATURES").unwrap_or_default();

    if !term_features.contains('P') {
        term_features.push('P');
    }

    builder.env("TERM_FEATURES", term_features);
    builder.envs(options.env.iter().map(|(k, v)| (k, v)));

    if let Some(dir) = options.cwd.as_deref() {
        builder.current_dir(dir);
    }

    unsafe {
        builder.pre_exec(move || prepare_pty_child(child_raw, main_raw));
    }

    // Subscribe to SIGCHLD before spawning so a fast-exiting child is never missed.
    let child_signals = signal(SignalKind::child())?;

    let mut child_process = builder.spawn().map_err(|error| {
        Error::new(
            error.kind(),
            format!(
                "failed to spawn command '{}': {error}",
                builder.get_program().to_string_lossy()
            ),
        )
    })?;

    set_nonblocking(owned_main.as_raw_fd())?;

    let pid = libc::pid_t::try_from(child_process.id())
        .map_err(|_| Error::other("child process id out of range"))?;

    let job = KillOnCloseJob::attach_or_kill(&mut child_process)?;

    // SAFETY: `owned_main` is an exclusively owned, open PTY master fd whose raw descriptor
    // stays unchanged for the entire lifetime of the `AsyncFd`.
    let master = unsafe { AsyncFd::register(owned_main) }?;

    Ok(UnixPty {
        master,
        pid,
        _child_process: child_process,
        child_status: ChildWaitStatus::Running,
        child_signals,
        job: Some(job),
    })
}

#[cfg(target_os = "macos")]
fn build_shell_command(shell_program: &str, args: &[String], user: &ShellUser) -> Command {
    let shell_name = shell_program.rsplit('/').next().unwrap_or(shell_program);

    let mut login_cmd = Command::new("/usr/bin/login");

    let hushlogin_path = Path::new(&user.home).join(".hushlogin");

    let flags = if hushlogin_path.exists() {
        "-qflp"
    } else {
        "-flp"
    };

    login_cmd.args([flags, &user.user]);

    let mut exec_cmd = format!(
        "exec -a {} {}",
        single_quoted(&format!("-{shell_name}")),
        single_quoted(shell_program)
    );

    for arg in args {
        exec_cmd.push(' ');
        exec_cmd.push_str(&single_quoted(arg));
    }

    login_cmd.args(["/bin/zsh", "-fc", &exec_cmd]);

    login_cmd
}

#[cfg(not(target_os = "macos"))]
fn build_shell_command(shell_program: &str, args: &[String], _user: &ShellUser) -> Command {
    let mut cmd = Command::new(shell_program);

    cmd.args(args);

    cmd
}

#[cfg(target_os = "macos")]
fn single_quoted(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn queue_bootstrap(main: RawFd, child: RawFd, bootstrap: &str) -> io::Result<()> {
    let bytes = bootstrap.as_bytes();

    let mut written = 0;

    while written < bytes.len() {
        let count = unsafe {
            libc::write(
                main,
                bytes[written..].as_ptr().cast(),
                bytes.len() - written,
            )
        };

        if count < 0 {
            return Err(Error::last_os_error());
        }

        written += count as usize;
    }

    let restored = create_termp();

    if unsafe { libc::tcsetattr(child, libc::TCSANOW, &restored) } != 0 {
        return Err(Error::last_os_error());
    }

    Ok(())
}

unsafe fn prepare_pty_child(child: RawFd, main: RawFd) -> io::Result<()> {
    unsafe {
        if libc::setsid() == -1 {
            return Err(Error::last_os_error());
        }

        #[allow(clippy::cast_lossless)]
        if libc::ioctl(child, libc::TIOCSCTTY as _, 0) < 0 {
            return Err(Error::last_os_error());
        }

        libc::close(child);
        libc::close(main);

        for sig in [
            libc::SIGCHLD,
            libc::SIGHUP,
            libc::SIGINT,
            libc::SIGQUIT,
            libc::SIGTERM,
            libc::SIGALRM,
        ] {
            libc::signal(sig, libc::SIG_DFL);
        }

        Ok(())
    }
}

fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL, 0) };

    if flags < 0 {
        return Err(Error::last_os_error());
    }

    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(Error::last_os_error());
    }

    Ok(())
}

fn require_executable_shell(shell: &str) -> io::Result<()> {
    let path = Path::new(shell);

    if path.is_absolute() || shell.contains('/') {
        if is_executable_file(path) {
            return Ok(());
        }

        return Err(Error::new(
            ErrorKind::NotFound,
            format!("shell `{shell}` is not an executable program"),
        ));
    }

    if let Some(path_var) = env::var_os("PATH") {
        for dir in env::split_paths(&path_var) {
            if is_executable_file(&dir.join(shell)) {
                return Ok(());
            }
        }
    }

    Err(Error::new(
        ErrorKind::NotFound,
        format!("shell `{shell}` was not found on PATH"),
    ))
}

fn terminal_type() -> &'static str {
    if terminfo_exists("xterm-256color") {
        "xterm-256color"
    } else {
        "xterm"
    }
}

fn terminfo_exists(terminfo: &str) -> bool {
    let first = terminfo.get(..1).unwrap_or_default();
    let first_hex = format!("{:x}", first.chars().next().unwrap_or_default() as usize);

    let check_path = |base: &Path| {
        base.join(first).join(terminfo).exists() || base.join(&first_hex).join(terminfo).exists()
    };

    if let Some(dir) = env::var_os("TERMINFO") {
        if check_path(Path::new(&dir)) {
            return true;
        }
    } else if let Some(home) = home_directory()
        && check_path(&home.join(".terminfo"))
    {
        return true;
    }

    if let Ok(dirs) = env::var("TERMINFO_DIRS") {
        for dir in dirs.split(':') {
            if !dir.is_empty() && check_path(Path::new(dir)) {
                return true;
            }
        }
    }

    if let Ok(prefix) = env::var("PREFIX") {
        let base = PathBuf::from(prefix);

        for sub in ["etc/terminfo", "lib/terminfo", "share/terminfo"] {
            if check_path(&base.join(sub)) {
                return true;
            }
        }
    }

    for system_dir in [
        "/etc/terminfo",
        "/lib/terminfo",
        "/usr/share/terminfo",
        "/boot/system/data/terminfo",
    ] {
        if check_path(Path::new(system_dir)) {
            return true;
        }
    }

    false
}

fn create_termp() -> libc::termios {
    let mut term: libc::termios = unsafe { MaybeUninit::zeroed().assume_init() };

    term.c_iflag = libc::ICRNL | libc::IXON | libc::IXANY | libc::IMAXBEL | libc::BRKINT;
    term.c_oflag = libc::OPOST | libc::ONLCR;
    term.c_cflag = libc::CREAD | libc::CS8 | libc::HUPCL;

    term.c_lflag = libc::ICANON
        | libc::ISIG
        | libc::IEXTEN
        | libc::ECHO
        | libc::ECHOE
        | libc::ECHOK
        | libc::ECHOKE
        | libc::ECHOCTL;

    #[cfg(not(target_os = "freebsd"))]
    {
        term.c_iflag |= libc::IUTF8;
    }

    term.c_cc[libc::VEOF] = 4;
    term.c_cc[libc::VEOL] = 255;
    term.c_cc[libc::VEOL2] = 255;
    term.c_cc[libc::VERASE] = 0x7f;
    term.c_cc[libc::VWERASE] = 23;
    term.c_cc[libc::VKILL] = 21;
    term.c_cc[libc::VREPRINT] = 18;
    term.c_cc[libc::VINTR] = 3;
    term.c_cc[libc::VQUIT] = 0x1c;
    term.c_cc[libc::VSUSP] = 26;
    term.c_cc[libc::VSTART] = 17;
    term.c_cc[libc::VSTOP] = 19;
    term.c_cc[libc::VLNEXT] = 22;
    term.c_cc[libc::VDISCARD] = 15;
    term.c_cc[libc::VMIN] = 1;
    term.c_cc[libc::VTIME] = 0;

    #[cfg(target_vendor = "apple")]
    {
        term.c_cc[libc::VDSUSP] = 25;
        term.c_cc[libc::VSTATUS] = 20;
    }

    term
}
