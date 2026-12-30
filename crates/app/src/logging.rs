//! Application file logging with startup log rotation and a non-blocking background writer.
//!
//! Each desktop launch rotates previous logs inside `<data_dir>/logs/`:
//! - Active session log: `log.log`
//! - Previous launches: `log-prev1.log`, `log-prev2.log`, ..., `log-prev4.log`
//!
//! At most [`MAX_LOG_FILES`] launch logs (including the current session) are retained.
//! Provider debug logs (`{provider_id}-{timestamp_ms}.log`) in the same directory are never
//! touched by rotation.

use std::cell::Cell;
#[cfg(target_os = "windows")]
use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, SyncSender};
#[cfg(not(target_os = "windows"))]
use std::sync::mpsc::{RecvError, TryRecvError, TrySendError};
#[cfg(not(target_os = "windows"))]
use std::thread::JoinHandle;
use std::time::Duration;
use std::{env, fmt, mem, panic, process, thread};

use chrono::Local;
#[cfg(target_os = "windows")]
use nmd_platform::thread_pool::{ThreadPoolPriority, WindowsThreadPool};
#[cfg(target_os = "windows")]
use parking_lot::{Condvar, Mutex};
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::time::FormatTime;
use tracing_subscriber::fmt::{self as ts_fmt, MakeWriter};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, registry};

use crate::app_identity::APP_VERSION;

/// Subdirectory under the application data directory where logs are stored.
pub const LOGS_DIR_NAME: &str = "logs";

/// Filename of the active session's log file.
pub const ACTIVE_LOG_FILE_NAME: &str = "log.log";

/// Total number of launch log files retained, including the current launch (`log.log` +
/// `log-prev1.log`..=`log-prev4.log`).
pub const MAX_LOG_FILES: usize = 5;

/// Primary environment variable for configuring log filter directives (falls back to `RUST_LOG`).
pub const LOG_FILTER_ENV: &str = "NMD_LOG";

const DEFAULT_LOG_DIRECTIVE: &str = "warn,NiuMaDev=info,nmd_chat_ui=info,nmd_chat=info,nmd_storage=info,nmd_terminal=info,nmd_terminal_ui=info,nmd_ui=info,nmd_updater=info";

const WRITER_CHANNEL_CAPACITY: usize = 8192;

#[cfg(not(target_os = "windows"))]
const LOG_WRITER_THREAD_NAME: &str = "nmd-log-writer";

const FLUSH_TIMEOUT: Duration = Duration::from_secs(2);

thread_local! {
    static IN_LOG_WRITER: Cell<bool> = const { Cell::new(false) };
}

struct InLogWriterGuard {
    previous: bool,
}

impl InLogWriterGuard {
    fn enter() -> Self {
        let previous = IN_LOG_WRITER.with(|flag| flag.replace(true));
        Self { previous }
    }
}

impl Drop for InLogWriterGuard {
    fn drop(&mut self) {
        IN_LOG_WRITER.with(|flag| flag.set(self.previous));
    }
}

fn is_in_log_writer() -> bool {
    IN_LOG_WRITER.with(Cell::get)
}

/// Returns `<data_dir>/logs`.
pub fn logs_dir_for(data_dir: &Path) -> PathBuf {
    data_dir.join(LOGS_DIR_NAME)
}

/// Returns the rotated filename for the `index`-th previous launch (`1` => `log-prev1.log`).
pub fn prev_log_file_name(index: usize) -> String {
    format!("log-prev{index}.log")
}

/// Lifetime guard for the background log writer.
///
/// Hold this in `main()` for the entire lifetime of the application so buffered records are
/// flushed before process exit.
pub struct LogGuard {
    writer: Option<BackgroundLogWriter>,
    #[cfg(not(target_os = "windows"))]
    thread: Option<JoinHandle<()>>,
}

impl Drop for LogGuard {
    fn drop(&mut self) {
        if let Some(writer) = self.writer.take() {
            writer.shutdown();
        }
        #[cfg(not(target_os = "windows"))]
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

/// Initializes startup log rotation, the background file writer, global `tracing` subscriber,
/// and panic-logging hook inside `<data_dir>/logs/`.
///
/// Failures are reported to stderr and return `None` without aborting application startup.
pub fn init_logging(data_dir: &Path) -> Option<LogGuard> {
    let logs_dir = logs_dir_for(data_dir);
    let log_path = logs_dir.join(ACTIVE_LOG_FILE_NAME);

    let guard = match start_background_log_writer(logs_dir, MAX_LOG_FILES) {
        Ok(guard) => guard,
        Err(err) => {
            eprintln!("NiuMaDev: failed to start log writer: {err}");
            return None;
        }
    };

    let writer = guard
        .writer
        .as_ref()
        .expect("started LogGuard always holds a writer")
        .clone();

    let filter = build_env_filter(
        env::var(LOG_FILTER_ENV).ok().as_deref(),
        env::var("RUST_LOG").ok().as_deref(),
    );

    let fmt_layer = ts_fmt::layer()
        .with_timer(LocalTimer)
        .with_ansi(false)
        .with_target(true)
        .with_thread_names(true)
        .with_thread_ids(true)
        .with_writer(writer.clone());

    if let Err(err) = registry().with(filter).with(fmt_layer).try_init() {
        eprintln!("NiuMaDev: failed to install tracing subscriber: {err}");
        drop(guard);
        return None;
    }

    install_panic_hook(writer);

    tracing::info!(
        version = APP_VERSION,
        pid = process::id(),
        log_file = %log_path.display(),
        "logging initialized"
    );

    Some(guard)
}

fn start_background_log_writer(logs_dir: PathBuf, max_files: usize) -> io::Result<LogGuard> {
    #[cfg(target_os = "windows")]
    {
        let writer = BackgroundLogWriter::new_for_dir(logs_dir, max_files);
        Ok(LogGuard {
            writer: Some(writer),
        })
    }

    #[cfg(not(target_os = "windows"))]
    {
        let (writer, thread) = BackgroundLogWriter::spawn_for_dir(logs_dir, max_files)?;
        Ok(LogGuard {
            writer: Some(writer),
            thread: Some(thread),
        })
    }
}

/// Rotates `log.log` and `log-prev{1..max_files-1}.log` inside `logs_dir`, then creates and
/// opens a fresh `log.log` for the current launch.
///
/// If `log.log` is locked by another running instance (notably on Windows), falls back to
/// `log-pid-{pid}.log` so the active instance's log is neither corrupted nor blocked.
pub fn rotate_and_open_log_file(logs_dir: &Path, max_files: usize) -> io::Result<(PathBuf, File)> {
    fs::create_dir_all(logs_dir)?;
    let max_prev = max_files.saturating_sub(1);
    let active_path = logs_dir.join(ACTIVE_LOG_FILE_NAME);

    if max_prev > 0 {
        let oldest = logs_dir.join(prev_log_file_name(max_prev));

        if let Err(err) = remove_if_exists(&oldest) {
            eprintln!(
                "NiuMaDev: failed to remove oldest log {}: {err}",
                oldest.display()
            );
        }

        for idx in (1..max_prev).rev() {
            let src = logs_dir.join(prev_log_file_name(idx));
            let dst = logs_dir.join(prev_log_file_name(idx + 1));

            if let Err(err) = rename_replacing(&src, &dst) {
                eprintln!(
                    "NiuMaDev: failed to rotate {} -> {}: {err}",
                    src.display(),
                    dst.display()
                );
            }
        }

        let first_prev = logs_dir.join(prev_log_file_name(1));

        if let Err(err) = rename_replacing(&active_path, &first_prev) {
            eprintln!(
                "NiuMaDev: failed to rotate {} -> {}: {err}; falling back to PID log",
                active_path.display(),
                first_prev.display()
            );

            let fallback_path = logs_dir.join(format!("log-pid-{}.log", process::id()));
            let fallback_file = open_fresh_log_file(&fallback_path)?;
            return Ok((fallback_path, fallback_file));
        }
    }

    match open_fresh_log_file(&active_path) {
        Ok(file) => Ok((active_path, file)),
        Err(err) => {
            eprintln!(
                "NiuMaDev: failed to open {}: {err}; falling back to PID log",
                active_path.display()
            );
            let fallback_path = logs_dir.join(format!("log-pid-{}.log", process::id()));
            let fallback_file = open_fresh_log_file(&fallback_path)?;
            Ok((fallback_path, fallback_file))
        }
    }
}

fn open_fresh_log_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)
}

fn remove_if_exists(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn rename_replacing(src: &Path, dst: &Path) -> io::Result<()> {
    match fs::symlink_metadata(src) {
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    }

    // Windows fails `fs::rename` if `dst` already exists, so remove it first.
    remove_if_exists(dst)?;

    fs::rename(src, dst)
}

fn build_env_filter(nmd_log: Option<&str>, rust_log: Option<&str>) -> EnvFilter {
    for (env_name, raw) in [(LOG_FILTER_ENV, nmd_log), ("RUST_LOG", rust_log)] {
        if let Some(value) = raw.map(str::trim).filter(|val| !val.is_empty()) {
            match EnvFilter::try_new(value) {
                Ok(filter) => return filter,
                Err(err) => {
                    eprintln!("NiuMaDev: invalid {env_name} directive {value:?}: {err}");
                }
            }
        }
    }

    EnvFilter::new(DEFAULT_LOG_DIRECTIVE)
}

fn install_panic_hook(writer: BackgroundLogWriter) {
    let previous = panic::take_hook();

    panic::set_hook(Box::new(move |info| {
        let current_thread = thread::current();
        let thread_name = current_thread.name().unwrap_or("<unnamed>");

        let payload = if let Some(msg) = info.payload().downcast_ref::<&str>() {
            *msg
        } else if let Some(msg) = info.payload().downcast_ref::<String>() {
            msg.as_str()
        } else {
            "<non-string panic payload>"
        };

        if let Some(location) = info.location() {
            tracing::error!(
                target: "NiuMaDev::panic",
                thread = thread_name,
                file = location.file(),
                line = location.line(),
                column = location.column(),
                "thread panicked: {payload}"
            );
        } else {
            tracing::error!(
                target: "NiuMaDev::panic",
                thread = thread_name,
                "thread panicked: {payload}"
            );
        }

        if !is_in_log_writer() {
            writer.flush_sync();
        }

        previous(info);
    }));
}

struct LocalTimer;

impl FormatTime for LocalTimer {
    fn format_time(&self, w: &mut Writer<'_>) -> fmt::Result {
        write!(w, "{}", Local::now().format("%Y-%m-%d %H:%M:%S%.6f"))
    }
}

enum LogCommand {
    Write(Vec<u8>),
    Flush(SyncSender<()>),
    #[cfg(not(target_os = "windows"))]
    Shutdown,
}

#[cfg(target_os = "windows")]
struct SharedLogQueue {
    commands: VecDeque<LogCommand>,
    draining: bool,
    shutdown: bool,
    closed: bool,
}

#[cfg(target_os = "windows")]
enum WriterSlot {
    Pending(Option<Box<dyn FnOnce() -> io::Result<File> + Send>>),
    Open(BufWriter<File>),
    Failed,
}

#[cfg(target_os = "windows")]
impl WriterSlot {
    fn ensure_open(&mut self) -> Option<&mut BufWriter<File>> {
        if let Self::Pending(init) = self {
            let open_file = init.take();

            *self = match open_file.map(|f| f()) {
                Some(Ok(file)) => Self::Open(BufWriter::new(file)),
                Some(Err(err)) => {
                    eprintln!("NiuMaDev: failed to open log file: {err}");
                    Self::Failed
                }
                None => Self::Failed,
            };
        }

        match self {
            Self::Open(writer) => Some(writer),
            Self::Pending(_) | Self::Failed => None,
        }
    }
}

#[cfg(target_os = "windows")]
struct PoolLogState {
    pool: WindowsThreadPool,
    queue: Mutex<SharedLogQueue>,
    idle_cv: Condvar,
    writer: Mutex<WriterSlot>,
    dropped: AtomicUsize,
}

#[cfg(target_os = "windows")]
struct PoolDrainResetGuard<'a> {
    state: &'a PoolLogState,
    completed: bool,
}

#[cfg(target_os = "windows")]
impl Drop for PoolDrainResetGuard<'_> {
    fn drop(&mut self) {
        if !self.completed {
            let mut queue = self.state.queue.lock();
            queue.draining = false;
            self.state.idle_cv.notify_all();
        }
    }
}

#[cfg(target_os = "windows")]
impl PoolLogState {
    fn schedule_drain(self: &Arc<Self>) {
        let state = Arc::clone(self);

        if let Err(err) = self.pool.submit(ThreadPoolPriority::Low, false, move || {
            state.drain();
        }) {
            eprintln!("NiuMaDev: failed to schedule log writer task: {err}");
            let mut queue = self.queue.lock();
            queue.draining = false;
            self.idle_cv.notify_all();
        }
    }

    fn drain(&self) {
        let _reentry = InLogWriterGuard::enter();
        let mut reset_guard = PoolDrainResetGuard {
            state: self,
            completed: false,
        };
        let mut slot = self.writer.lock();
        let mut writer = slot.ensure_open();

        loop {
            let batch = {
                let mut queue = self.queue.lock();

                if queue.commands.is_empty() {
                    queue.draining = false;
                    reset_guard.completed = true;
                    self.idle_cv.notify_all();
                    break;
                }

                mem::take(&mut queue.commands)
            };

            for cmd in batch {
                handle_log_command(cmd, writer.as_deref_mut(), &self.dropped);
            }

            if let Some(buf_writer) = writer.as_deref_mut() {
                flush_dropped_notice(buf_writer, &self.dropped);
                let _ = buf_writer.flush();
            }
        }
    }

    fn drain_remaining_on_shutdown(&self) {
        let _reentry = InLogWriterGuard::enter();

        let remaining = {
            let mut queue = self.queue.lock();
            mem::take(&mut queue.commands)
        };

        let mut slot = self.writer.lock();
        let mut writer = slot.ensure_open();

        for cmd in remaining {
            handle_log_command(cmd, writer.as_deref_mut(), &self.dropped);
        }

        if let Some(buf_writer) = writer {
            flush_dropped_notice(buf_writer, &self.dropped);
            let _ = buf_writer.flush();
        }
    }
}

#[cfg(target_os = "windows")]
#[derive(Clone)]
struct BackgroundLogWriter {
    state: Arc<PoolLogState>,
}

#[cfg(target_os = "windows")]
impl BackgroundLogWriter {
    fn new_for_dir(logs_dir: PathBuf, max_files: usize) -> Self {
        Self::new_with_init(move || {
            rotate_and_open_log_file(&logs_dir, max_files).map(|(_path, file)| file)
        })
    }

    fn new_with_init(open_file: impl FnOnce() -> io::Result<File> + Send + 'static) -> Self {
        let state = Arc::new(PoolLogState {
            pool: WindowsThreadPool::process_default(),
            queue: Mutex::new(SharedLogQueue {
                commands: VecDeque::new(),
                draining: true,
                shutdown: false,
                closed: false,
            }),
            idle_cv: Condvar::new(),
            writer: Mutex::new(WriterSlot::Pending(Some(Box::new(open_file)))),
            dropped: AtomicUsize::new(0),
        });

        // Kick off startup rotation and file creation off the main thread immediately; once
        // drained, the worker returns to the Windows default thread pool with zero idle threads.
        state.schedule_drain();

        Self { state }
    }

    fn send_bytes(&self, bytes: Vec<u8>) {
        if bytes.is_empty() {
            return;
        }

        let should_schedule = {
            let mut queue = self.state.queue.lock();

            if queue.shutdown || queue.closed {
                return;
            }

            if queue.commands.len() >= WRITER_CHANNEL_CAPACITY {
                self.state.dropped.fetch_add(1, Ordering::Relaxed);
                return;
            }

            queue.commands.push_back(LogCommand::Write(bytes));

            if queue.draining {
                false
            } else {
                queue.draining = true;
                true
            }
        };

        if should_schedule {
            self.state.schedule_drain();
        }
    }

    fn flush_sync(&self) {
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);

        let should_schedule = {
            let mut queue = self.state.queue.lock();

            if queue.closed {
                return;
            }

            queue.commands.push_back(LogCommand::Flush(ack_tx));

            if queue.draining {
                false
            } else {
                queue.draining = true;
                true
            }
        };

        if should_schedule {
            self.state.schedule_drain();
        }

        let _ = ack_rx.recv_timeout(FLUSH_TIMEOUT);
    }

    fn shutdown(&self) {
        {
            let mut queue = self.state.queue.lock();
            queue.shutdown = true;

            while queue.draining {
                let wait = self.state.idle_cv.wait_for(&mut queue, FLUSH_TIMEOUT);
                if wait.timed_out() {
                    break;
                }
            }

            queue.closed = true;
        }

        self.state.drain_remaining_on_shutdown();
    }
}

#[cfg(not(target_os = "windows"))]
#[derive(Clone)]
struct BackgroundLogWriter {
    tx: SyncSender<LogCommand>,
    dropped: Arc<AtomicUsize>,
}

#[cfg(not(target_os = "windows"))]
impl BackgroundLogWriter {
    fn spawn_for_dir(logs_dir: PathBuf, max_files: usize) -> io::Result<(Self, JoinHandle<()>)> {
        Self::spawn_with_init(move || {
            rotate_and_open_log_file(&logs_dir, max_files).map(|(_path, file)| file)
        })
    }

    fn spawn_with_init(
        open_file: impl FnOnce() -> io::Result<File> + Send + 'static,
    ) -> io::Result<(Self, JoinHandle<()>)> {
        let (tx, rx) = mpsc::sync_channel::<LogCommand>(WRITER_CHANNEL_CAPACITY);
        let dropped = Arc::new(AtomicUsize::new(0));
        let worker_dropped = Arc::clone(&dropped);

        let handle = thread::Builder::new()
            .name(LOG_WRITER_THREAD_NAME.to_string())
            .spawn(move || {
                let _reentry = InLogWriterGuard::enter();

                let mut writer = match open_file() {
                    Ok(file) => Some(BufWriter::new(file)),
                    Err(err) => {
                        eprintln!("NiuMaDev: failed to open log file: {err}");
                        None
                    }
                };

                loop {
                    let first = match rx.recv() {
                        Ok(cmd) => cmd,
                        Err(RecvError) => break,
                    };

                    if !handle_log_command(first, writer.as_mut(), &worker_dropped) {
                        break;
                    }

                    // Drain any bursts queued while writing, then flush once at the end of the
                    // batch so logs remain visible in near-real-time without a syscall per line.
                    let mut should_stop = false;

                    loop {
                        match rx.try_recv() {
                            Ok(cmd) => {
                                if !handle_log_command(cmd, writer.as_mut(), &worker_dropped) {
                                    should_stop = true;
                                    break;
                                }
                            }
                            Err(TryRecvError::Empty) => break,
                            Err(TryRecvError::Disconnected) => {
                                should_stop = true;
                                break;
                            }
                        }
                    }

                    if let Some(writer) = writer.as_mut() {
                        flush_dropped_notice(writer, &worker_dropped);
                        let _ = writer.flush();
                    }
                    if should_stop {
                        break;
                    }
                }

                if let Some(writer) = writer.as_mut() {
                    flush_dropped_notice(writer, &worker_dropped);
                    let _ = writer.flush();
                }
            })?;

        Ok((Self { tx, dropped }, handle))
    }

    fn send_bytes(&self, bytes: Vec<u8>) {
        if bytes.is_empty() {
            return;
        }

        match self.tx.try_send(LogCommand::Write(bytes)) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
            Err(TrySendError::Disconnected(_)) => {}
        }
    }

    fn flush_sync(&self) {
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        if self.tx.send(LogCommand::Flush(ack_tx)).is_ok() {
            let _ = ack_rx.recv_timeout(FLUSH_TIMEOUT);
        }
    }

    fn shutdown(&self) {
        let _ = self.tx.send(LogCommand::Shutdown);
    }
}

fn handle_log_command(
    cmd: LogCommand,
    writer: Option<&mut BufWriter<File>>,
    dropped: &AtomicUsize,
) -> bool {
    match cmd {
        LogCommand::Write(bytes) => {
            if let Some(writer) = writer {
                flush_dropped_notice(writer, dropped);
                let _ = writer.write_all(&bytes);
            }
            true
        }
        LogCommand::Flush(ack) => {
            if let Some(writer) = writer {
                flush_dropped_notice(writer, dropped);
                let _ = writer.flush();
            }
            let _ = ack.send(());
            true
        }
        #[cfg(not(target_os = "windows"))]
        LogCommand::Shutdown => false,
    }
}

fn flush_dropped_notice(writer: &mut BufWriter<File>, dropped: &AtomicUsize) {
    let count = dropped.swap(0, Ordering::AcqRel);

    if count > 0 {
        let ts = Local::now().format("%Y-%m-%d %H:%M:%S%.6f");
        let _ = writeln!(
            writer,
            "{ts}  WARN NiuMaDev::logging: dropped {count} log event(s) due to writer backpressure"
        );
    }
}

struct EventBufferWriter {
    target: BackgroundLogWriter,
    buffer: Vec<u8>,
}

impl Write for EventBufferWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        // Strip embedded NUL bytes (for example from OS/font-kit error strings) so the log file
        // stays plain UTF-8 text instead of looking binary to editors and tools.
        if buf.contains(&0) {
            self.buffer
                .extend(buf.iter().copied().filter(|&byte| byte != 0));
        } else {
            self.buffer.extend_from_slice(buf);
        }

        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if !self.buffer.is_empty() {
            let bytes = mem::take(&mut self.buffer);
            self.target.send_bytes(bytes);
        }
        Ok(())
    }
}

impl Drop for EventBufferWriter {
    fn drop(&mut self) {
        if !self.buffer.is_empty() {
            let bytes = mem::take(&mut self.buffer);
            self.target.send_bytes(bytes);
        }
    }
}

impl<'a> MakeWriter<'a> for BackgroundLogWriter {
    type Writer = EventBufferWriter;

    fn make_writer(&'a self) -> Self::Writer {
        EventBufferWriter {
            target: self.clone(),
            buffer: Vec::with_capacity(256),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Write;

    use tempfile::tempdir;

    use super::*;

    #[test]
    fn rotation_retains_five_most_recent_launches_in_order() {
        let dir = tempdir().expect("temp dir");
        let logs_dir = logs_dir_for(dir.path());

        // Provider debug log in the same directory must never be touched by rotation.
        fs::create_dir_all(&logs_dir).expect("create logs dir");
        let provider_log = logs_dir.join("antigravity-1700000000000.log");
        fs::write(&provider_log, "provider-debug-data").expect("write provider log");

        for launch in 1..=7 {
            let (path, mut file) =
                rotate_and_open_log_file(&logs_dir, MAX_LOG_FILES).expect("rotate and open");
            assert_eq!(path, logs_dir.join(ACTIVE_LOG_FILE_NAME));
            write!(file, "launch-{launch}").expect("write launch content");
            file.flush().expect("flush");
        }

        assert_eq!(
            fs::read_to_string(logs_dir.join("log.log")).expect("read active log"),
            "launch-7"
        );
        assert_eq!(
            fs::read_to_string(logs_dir.join("log-prev1.log")).expect("read prev1"),
            "launch-6"
        );
        assert_eq!(
            fs::read_to_string(logs_dir.join("log-prev2.log")).expect("read prev2"),
            "launch-5"
        );
        assert_eq!(
            fs::read_to_string(logs_dir.join("log-prev3.log")).expect("read prev3"),
            "launch-4"
        );
        assert_eq!(
            fs::read_to_string(logs_dir.join("log-prev4.log")).expect("read prev4"),
            "launch-3"
        );
        assert!(!logs_dir.join("log-prev5.log").exists());
        assert_eq!(
            fs::read_to_string(&provider_log).expect("provider log untouched"),
            "provider-debug-data"
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_pool_log_writer_flushes_multiple_bursts_and_shuts_down_cleanly() {
        let dir = tempdir().expect("temp dir");
        let log_path = dir.path().join("log.log");
        let open_path = log_path.clone();

        let writer = BackgroundLogWriter::new_with_init(move || open_fresh_log_file(&open_path));

        writer.send_bytes(b"first-line\n".to_vec());
        writer.send_bytes(b"second-line\n".to_vec());
        writer.flush_sync();

        assert_eq!(
            fs::read_to_string(&log_path).expect("read after first burst"),
            "first-line\nsecond-line\n"
        );

        // Send another burst after the worker returned to idle, then flush via shutdown.
        writer.send_bytes(b"third-line\n".to_vec());
        writer.shutdown();

        assert_eq!(
            fs::read_to_string(&log_path).expect("read after shutdown"),
            "first-line\nsecond-line\nthird-line\n"
        );
        assert!(!is_in_log_writer());
    }
}
