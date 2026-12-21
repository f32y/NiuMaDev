use std::borrow::Cow;
use std::collections::HashMap;
use std::io;
use std::mem::size_of;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

use nmd_base::id::TerminalId;
use nmd_platform::ProcessTracker;
use nmd_protocol::terminal::{
    TERMINAL_BLOCK_BUDGET_DEFAULT_BYTES, TERMINAL_KITTY_STORAGE_LIMIT_BYTES,
    TERMINAL_SCROLLBACK_DEFAULT_BYTES,
};
use parking_lot::Mutex;
use tokio::runtime::Handle as TokioHandle;
use tokio::sync::{mpsc, oneshot};

use crate::blocks::{BlockSnapshot, BlockSnapshotStore};
use crate::frame::{FrameStore, PublishedFrame};
use crate::ghostty::{
    BlockReader, CursorShape, GhosttyTerminal, KeyInput, MouseEventInput, OptionAsAlt,
    TerminalInitConfig, TerminalModes, TerminalPalette,
};
#[cfg(windows)]
use crate::profiles::{command_basename, is_powershell_command};
use crate::pty::{
    AsyncPty, ProcessTree, PtySize, PtySpawnOptions, USES_CONPTY, resolve_cwd_with_fallback,
    resolve_default_shell, spawn_pty,
};
use crate::shell_integration::resolve_shell_integration;
use crate::termio::{TerminalEvent, Termio, TermioCmd, TermioInit, WakeHook};

/// Runtime-agnostic async receiver for `TerminalEvent` messages emitted by a `TerminalSession`.
///
/// Wraps the internal channel so downstream UI crates (`nmd_terminal_ui`) do not need to depend
/// directly on `tokio`.
pub struct TerminalEventReceiver {
    rx: mpsc::UnboundedReceiver<TerminalEvent>,
}

impl TerminalEventReceiver {
    pub(crate) fn new(rx: mpsc::UnboundedReceiver<TerminalEvent>) -> Self {
        Self { rx }
    }

    pub async fn recv(&mut self) -> Option<TerminalEvent> {
        self.rx.recv().await
    }

    pub fn try_recv(&mut self) -> Option<TerminalEvent> {
        self.rx.try_recv().ok()
    }
}

/// Configuration for creating a `TerminalSession`.
#[derive(Clone)]
pub struct SessionConfig {
    pub shell: Option<String>,
    pub args: Vec<String>,
    pub cwd: Option<String>,
    pub fallback_cwd: Option<String>,
    pub env: Vec<(String, String)>,
    pub starting_title: Option<String>,
    pub size: PtySize,
    pub palette: TerminalPalette,
    pub cursor_shape: CursorShape,
    pub command_blocks: bool,
    pub shell_integration: bool,
    pub data_dir: Option<PathBuf>,
    pub scrollback_bytes: usize,
    pub block_budget_bytes: usize,
    pub kitty_storage_limit_bytes: usize,
    pub visible: bool,
    pub wake: Option<WakeHook>,

    /// When `true` and `wake` is attached, `TerminalEvent::FrameReady` is signaled exclusively
    /// through `wake` instead of also pushing onto the unbounded `event_tx` channel.
    pub suppress_frame_ready_events: bool,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            shell: None,
            args: Vec::new(),
            cwd: None,
            fallback_cwd: None,
            env: Vec::new(),
            starting_title: None,
            size: PtySize::default(),
            palette: TerminalPalette::default(),
            cursor_shape: CursorShape::Block,
            command_blocks: true,
            shell_integration: true,
            data_dir: None,
            scrollback_bytes: TERMINAL_SCROLLBACK_DEFAULT_BYTES,
            block_budget_bytes: TERMINAL_BLOCK_BUDGET_DEFAULT_BYTES,
            kitty_storage_limit_bytes: TERMINAL_KITTY_STORAGE_LIMIT_BYTES,
            visible: true,
            wake: None,
            suppress_frame_ready_events: false,
        }
    }
}

/// Per-session terminal memory breakdown reported to diagnostics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TerminalMemoryStats {
    pub internal_bytes: usize,
    pub history_bytes: usize,
    pub block_bytes: usize,
    pub block_count: usize,
}

struct SessionInner {
    cmd_tx: mpsc::UnboundedSender<TermioCmd>,
    frame_store: Arc<FrameStore>,
    block_snapshots: Arc<BlockSnapshotStore>,
    block_reader: BlockReader,
    vt_modes: Arc<AtomicU32>,
    vt_bytes: Arc<AtomicUsize>,
    process_tree: Option<ProcessTree>,
    shell: String,
    uses_conpty: bool,
}

/// Thread-safe, cheaply cloneable handle to a running terminal session.
#[derive(Clone)]
pub struct TerminalSession {
    inner: Arc<SessionInner>,
}

impl TerminalSession {
    /// Spawns a local PTY shell and starts its single-owner `Termio` actor on `runtime`.
    pub fn spawn_local(
        runtime: &TokioHandle,
        config: SessionConfig,
    ) -> io::Result<(Self, TerminalEventReceiver)> {
        let shell = config
            .shell
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .unwrap_or_else(resolve_default_shell);

        let mut args = config.args.clone();
        let mut env = config.env.clone();
        let mut bootstrap = None;

        if config.shell_integration
            && let Some(integration) =
                resolve_shell_integration(&shell, &args, config.data_dir.as_deref())
        {
            args = integration.args;

            env.extend(integration.env);

            bootstrap = integration.bootstrap;
        }

        #[cfg(windows)]
        ensure_git_bash_preserves_cwd(&shell, &args, &mut env);

        let spawn_opts = PtySpawnOptions {
            shell: shell.clone(),
            args,
            cwd: resolve_cwd_with_fallback(config.cwd.as_deref(), config.fallback_cwd.as_deref()),
            env,
            size: config.size,
            starting_title: config.starting_title.clone(),
            bootstrap,
        };

        let _guard = runtime.enter();
        let pty = spawn_pty(&spawn_opts)?;

        #[cfg(windows)]
        let powershell_compat = USES_CONPTY && is_powershell_command(&shell);

        Self::from_pty_inner(
            runtime,
            pty,
            shell,
            USES_CONPTY,
            #[cfg(windows)]
            powershell_compat,
            config,
        )
    }

    /// Starts a `TerminalSession` backed by an arbitrary `AsyncPty` (such as `MockPty`).
    pub fn from_pty<P: AsyncPty>(
        runtime: &TokioHandle,
        pty: P,
        config: SessionConfig,
    ) -> io::Result<(Self, TerminalEventReceiver)> {
        let shell = config
            .shell
            .clone()
            .unwrap_or_else(|| "mock-shell".to_string());

        Self::from_pty_inner(
            runtime,
            pty,
            shell,
            false,
            #[cfg(windows)]
            false,
            config,
        )
    }

    fn from_pty_inner<P: AsyncPty>(
        runtime: &TokioHandle,
        pty: P,
        shell: String,
        uses_conpty: bool,
        #[cfg(windows)] powershell_compat: bool,
        config: SessionConfig,
    ) -> io::Result<(Self, TerminalEventReceiver)> {
        let mut ghostty = GhosttyTerminal::new(TerminalInitConfig {
            cols: config.size.cols.max(1),
            rows: config.size.rows.max(1),
            cell_width_px: u32::from(config.size.cell_width.max(1)),
            cell_height_px: u32::from(config.size.cell_height.max(1)),
            scrollback_bytes: config.scrollback_bytes,
            block_budget_bytes: config.block_budget_bytes,
            kitty_storage_limit_bytes: config.kitty_storage_limit_bytes,
            enable_conpty_grapheme_clustering: uses_conpty,
            palette: config.palette,
        })
        .map_err(|error| io::Error::other(error.to_string()))?;

        let _ = ghostty.set_default_cursor_shape(config.cursor_shape);

        let block_reader = ghostty.block_reader();
        let vt_bytes = ghostty.vt_bytes_counter();
        let process_tree = pty.process_tree();

        let frame_store = Arc::new(FrameStore::new(PublishedFrame::empty(
            config.size.cols,
            config.size.rows,
            &config.palette,
        )));

        let block_snapshots = Arc::new(BlockSnapshotStore::new());
        let vt_modes = Arc::new(AtomicU32::new(ghostty.read_modes().bits()));

        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (event_tx, event_rx) = mpsc::unbounded_channel();

        let actor = Termio::new(TermioInit {
            pty,
            ghostty,
            frame_store: Arc::clone(&frame_store),
            block_snapshots: Arc::clone(&block_snapshots),
            vt_modes: Arc::clone(&vt_modes),
            cmd_rx,
            event_tx,
            wake: config.wake,
            suppress_frame_ready_events: config.suppress_frame_ready_events,
            command_blocks: config.command_blocks,
            #[cfg(windows)]
            powershell_compat,
            visible: config.visible,
        });

        runtime.spawn(actor.run());

        let session = Self {
            inner: Arc::new(SessionInner {
                cmd_tx,
                frame_store,
                block_snapshots,
                block_reader,
                vt_modes,
                vt_bytes,
                process_tree,
                shell,
                uses_conpty,
            }),
        };

        Ok((session, TerminalEventReceiver::new(event_rx)))
    }

    pub fn shell(&self) -> &str {
        &self.inner.shell
    }

    pub fn uses_conpty(&self) -> bool {
        self.inner.uses_conpty
    }

    pub fn frame_store(&self) -> &Arc<FrameStore> {
        &self.inner.frame_store
    }

    pub fn latest_frame(&self) -> Arc<PublishedFrame> {
        self.inner.frame_store.load()
    }

    /// Loads the latest immutable snapshot of frozen command blocks in O(1) without blocking `Termio`.
    pub fn block_snapshot(&self) -> Arc<BlockSnapshot> {
        self.inner.block_snapshots.load()
    }

    pub fn block_reader(&self) -> &BlockReader {
        &self.inner.block_reader
    }

    pub fn modes(&self) -> TerminalModes {
        TerminalModes::from_bits_truncate(self.inner.vt_modes.load(Ordering::Relaxed))
    }

    pub fn process_tree(&self) -> Option<ProcessTree> {
        self.inner.process_tree.clone()
    }

    /// Returns a cross-platform tracker for enumerating live OS PIDs under this terminal PTY.
    pub fn process_tracker(&self) -> Option<ProcessTracker> {
        #[cfg(windows)]
        {
            self.inner
                .process_tree
                .clone()
                .map(ProcessTracker::from_windows_job)
        }

        #[cfg(unix)]
        {
            self.inner
                .process_tree
                .as_ref()
                .and_then(ProcessTree::pgid)
                .map(|pgid| ProcessTracker::from_pid_and_group(Some(pgid), Some(pgid)))
        }

        #[cfg(not(any(windows, unix)))]
        {
            None
        }
    }

    pub fn total_blocks_bytes(&self) -> usize {
        self.inner.block_snapshots.total_bytes()
    }

    /// Samples terminal native VT history bytes, frozen block bytes, and Rust session metadata.
    pub fn memory_stats(&self) -> TerminalMemoryStats {
        let block_snapshot = self.block_snapshot();
        let vt_total = self.inner.vt_bytes.load(Ordering::Relaxed);
        let vt_blocks = block_snapshot.total_bytes();
        let vt_history = vt_total.saturating_sub(vt_blocks);
        let frame_bytes = self.latest_frame().estimated_bytes();
        let block_meta = block_snapshot.metadata_heap_bytes();
        let internal_bytes = size_of::<SessionInner>() + self.inner.shell.capacity();

        TerminalMemoryStats {
            internal_bytes,
            history_bytes: vt_history.saturating_add(frame_bytes),
            block_bytes: vt_blocks.saturating_add(block_meta),
            block_count: block_snapshot.entries().len(),
        }
    }

    pub fn send_input(&self, bytes: impl Into<Cow<'static, [u8]>>) {
        let _ = self.inner.cmd_tx.send(TermioCmd::Input(bytes.into()));
    }

    pub fn send_key(&self, input: KeyInput, option_as_alt: OptionAsAlt) {
        let _ = self.inner.cmd_tx.send(TermioCmd::EncodeKey {
            input,
            option_as_alt,
        });
    }

    pub fn send_mouse(&self, input: MouseEventInput) {
        let _ = self.inner.cmd_tx.send(TermioCmd::EncodeMouse { input });
    }

    pub fn send_focus(&self, focused: bool) {
        let _ = self.inner.cmd_tx.send(TermioCmd::Focus(focused));
    }

    pub fn paste_text(&self, text: String, from_clipboard: bool, allow_unsafe: bool) {
        let _ = self.inner.cmd_tx.send(TermioCmd::Paste {
            text,
            from_clipboard,
            allow_unsafe,
        });
    }

    /// Formats and inserts a command string into the PTY on the `Termio` actor thread without
    /// pressing Enter, keeping `ghostty_paste_encode` FFI work off the UI thread.
    pub fn paste_command_without_executing(&self, command: String) {
        let _ = self.inner.cmd_tx.send(TermioCmd::PasteCommand(command));
    }

    pub fn resize(&self, size: PtySize) {
        let _ = self.inner.cmd_tx.send(TermioCmd::Resize(size));
    }

    pub fn scroll_delta(&self, delta: isize) {
        let _ = self.inner.cmd_tx.send(TermioCmd::ScrollDelta(delta));
    }

    pub fn scroll_to(&self, row: u64) {
        let _ = self.inner.cmd_tx.send(TermioCmd::ScrollTo(row));
    }

    pub fn scroll_to_bottom(&self) {
        let _ = self.inner.cmd_tx.send(TermioCmd::ScrollToBottom);
    }

    /// Requests a specific screen-row window of live scrollback rows (`PointTag::SCREEN` indices)
    /// to be snapshotted into `PublishedFrame::live_scrollback` in BlockList mode.
    /// Passing `None` returns to the lightweight default tail overscan.
    pub fn set_live_scrollback_window(&self, window: Option<Range<usize>>) {
        let _ = self
            .inner
            .cmd_tx
            .send(TermioCmd::SetLiveScrollbackWindow(window));
    }

    pub fn set_visible(&self, visible: bool) {
        let _ = self.inner.cmd_tx.send(TermioCmd::SetVisible(visible));
    }

    pub fn set_palette(&self, palette: TerminalPalette) {
        let _ = self.inner.cmd_tx.send(TermioCmd::SetPalette(palette));
    }

    pub fn set_cursor_shape(&self, shape: CursorShape) {
        let _ = self.inner.cmd_tx.send(TermioCmd::SetCursorShape(shape));
    }

    pub fn set_command_blocks(&self, enabled: bool) {
        let _ = self.inner.cmd_tx.send(TermioCmd::SetCommandBlocks(enabled));
    }

    pub fn clear(&self) {
        let _ = self.inner.cmd_tx.send(TermioCmd::Clear);
    }

    pub fn shutdown(&self) {
        let _ = self.inner.cmd_tx.send(TermioCmd::Shutdown);
    }

    /// Requests actor shutdown and awaits completion of PTY teardown and `GhosttyTerminal` drop.
    pub async fn shutdown_and_wait(&self) {
        let (tx, rx) = oneshot::channel();

        if self.inner.cmd_tx.send(TermioCmd::ShutdownAck(tx)).is_ok() {
            let _ = rx.await;
        }
    }
}

#[derive(Default)]
struct RegistryEntry {
    session: Option<TerminalSession>,
    spawn_token: Option<u64>,
}

#[derive(Default)]
struct RegistryState {
    entries: HashMap<TerminalId, RegistryEntry>,
}

/// Runtime registry of live `TerminalSession`s indexed by `TerminalId`, with
/// monotonic spawn tokens so cancelled/superseded spawns cannot leak PTYs.
pub struct TerminalRuntimeRegistry {
    runtime: TokioHandle,
    state: Mutex<RegistryState>,
    next_token: AtomicU64,
}

impl TerminalRuntimeRegistry {
    pub fn new(runtime: TokioHandle) -> Self {
        Self {
            runtime,
            state: Mutex::new(RegistryState::default()),
            next_token: AtomicU64::new(1),
        }
    }

    /// Reserves a monotonic spawn token for `id`. If `remove_and_shutdown` or a
    /// newer spawn runs before `spawn_local_for` commits, the earlier spawn is discarded.
    pub fn begin_spawn(&self, id: &TerminalId) -> u64 {
        let token = self.next_token.fetch_add(1, Ordering::Relaxed);

        self.state
            .lock()
            .entries
            .entry(id.clone())
            .or_default()
            .spawn_token = Some(token);

        token
    }

    /// Spawns a local PTY for `id` and atomically commits it if `token` is still current.
    /// If superseded or cancelled, the newly spawned session is shut down outside the lock.
    pub fn spawn_local_for(
        &self,
        id: TerminalId,
        token: u64,
        config: SessionConfig,
    ) -> io::Result<Option<(TerminalSession, TerminalEventReceiver)>> {
        let (session, events) = TerminalSession::spawn_local(&self.runtime, config)?;

        Ok(self
            .commit_spawn(id, token, session)
            .map(|committed| (committed, events)))
    }

    fn commit_spawn(
        &self,
        id: TerminalId,
        token: u64,
        session: TerminalSession,
    ) -> Option<TerminalSession> {
        let (committed, to_shutdown) = {
            let mut state = self.state.lock();

            if let Some(entry) = state.entries.get_mut(&id)
                && entry.spawn_token == Some(token)
            {
                let previous = entry.session.replace(session.clone());

                (Some(session), previous)
            } else {
                (None, Some(session))
            }
        };

        if let Some(old) = to_shutdown {
            old.shutdown();
        }

        committed
    }

    pub fn insert_session(&self, id: TerminalId, session: TerminalSession) {
        let previous = self
            .state
            .lock()
            .entries
            .entry(id)
            .or_default()
            .session
            .replace(session);

        if let Some(old) = previous {
            old.shutdown();
        }
    }

    pub fn get(&self, id: &TerminalId) -> Option<TerminalSession> {
        self.state
            .lock()
            .entries
            .get(id)
            .and_then(|entry| entry.session.clone())
    }

    pub fn remove_and_shutdown(&self, id: &TerminalId) -> bool {
        let removed = self
            .state
            .lock()
            .entries
            .remove(id)
            .and_then(|entry| entry.session);

        if let Some(session) = removed {
            session.shutdown();

            true
        } else {
            false
        }
    }

    pub fn shutdown_all(&self) {
        let drained: Vec<TerminalSession> = self
            .state
            .lock()
            .entries
            .drain()
            .filter_map(|(_, entry)| entry.session)
            .collect();

        for session in drained {
            session.shutdown();
        }
    }

    pub fn active_count(&self) -> usize {
        self.state
            .lock()
            .entries
            .values()
            .filter(|entry| entry.session.is_some())
            .count()
    }

    pub fn sessions_snapshot(&self) -> Vec<(TerminalId, TerminalSession)> {
        self.state
            .lock()
            .entries
            .iter()
            .filter_map(|(id, entry)| entry.session.clone().map(|s| (id.clone(), s)))
            .collect()
    }

    pub fn total_blocks_bytes(&self) -> usize {
        let sessions: Vec<TerminalSession> = self
            .state
            .lock()
            .entries
            .values()
            .filter_map(|entry| entry.session.clone())
            .collect();

        sessions
            .iter()
            .map(TerminalSession::total_blocks_bytes)
            .sum()
    }
}

/// Tells MSYS2/Git Bash `/etc/profile` to keep the inherited PTY working directory
/// instead of running `cd "$HOME"` when launched as a login shell.
#[cfg(windows)]
fn ensure_git_bash_preserves_cwd(shell: &str, args: &[String], env: &mut Vec<(String, String)>) {
    let base = command_basename(shell);

    if !base.eq_ignore_ascii_case("bash") && !base.eq_ignore_ascii_case("bash.exe") {
        return;
    }

    let is_login = args.iter().any(|arg| {
        arg == "--login"
            || arg == "-l"
            || (arg.starts_with('-') && !arg.starts_with("--") && arg[1..].contains('l'))
    });

    if !is_login {
        return;
    }

    let already_set = env
        .iter()
        .any(|(key, _)| key.eq_ignore_ascii_case("CHERE_INVOKING"));

    if !already_set {
        env.push(("CHERE_INVOKING".to_string(), "1".to_string()));
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::runtime::Builder;
    use tokio::time;

    use super::*;
    use crate::pty::MockPty;

    #[test]
    fn cancelled_and_superseded_spawns_never_leak_sessions() {
        let rt = Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime");

        let registry = TerminalRuntimeRegistry::new(rt.handle().clone());
        let id = TerminalId::from("term-race-1");

        // 1. Spawn cancelled before commit must shut down immediately and leave registry empty.
        let token_a = registry.begin_spawn(&id);
        let (pty_a, ctrl_a) = MockPty::pair();

        let (session_a, _events_a) =
            TerminalSession::from_pty(rt.handle(), pty_a, SessionConfig::default())
                .expect("mock session A");

        assert!(!registry.remove_and_shutdown(&id));
        assert!(
            registry
                .commit_spawn(id.clone(), token_a, session_a)
                .is_none()
        );
        assert_eq!(registry.active_count(), 0);

        rt.block_on(async {
            for _ in 0..50 {
                if ctrl_a.is_closed() {
                    break;
                }

                time::sleep(Duration::from_millis(10)).await;
            }
        });

        assert!(ctrl_a.is_closed(), "cancelled spawn must shut down its PTY");

        // 2. Superseded token must not overwrite newer spawn and must shut down cleanly.
        let token_b = registry.begin_spawn(&id);
        let token_c = registry.begin_spawn(&id);
        let (pty_b, ctrl_b) = MockPty::pair();
        let (pty_c, ctrl_c) = MockPty::pair();

        let (session_b, _events_b) =
            TerminalSession::from_pty(rt.handle(), pty_b, SessionConfig::default())
                .expect("mock session B");

        let (session_c, _events_c) =
            TerminalSession::from_pty(rt.handle(), pty_c, SessionConfig::default())
                .expect("mock session C");

        assert!(
            registry
                .commit_spawn(id.clone(), token_b, session_b)
                .is_none()
        );

        let committed_c = registry
            .commit_spawn(id.clone(), token_c, session_c)
            .expect("latest token must commit");

        assert_eq!(registry.active_count(), 1);
        assert!(!ctrl_c.is_closed());

        rt.block_on(async {
            for _ in 0..50 {
                if ctrl_b.is_closed() {
                    break;
                }

                time::sleep(Duration::from_millis(10)).await;
            }

            committed_c.shutdown_and_wait().await;
        });

        assert!(
            ctrl_b.is_closed(),
            "superseded spawn must shut down its PTY"
        );
        assert!(
            ctrl_c.is_closed(),
            "shutdown_and_wait must close active PTY"
        );
    }

    #[cfg(windows)]
    #[test]
    fn git_bash_login_injects_chere_invoking() {
        let login_args = vec!["--login".to_string(), "-i".to_string()];

        let mut env = Vec::new();

        ensure_git_bash_preserves_cwd(r"C:\Program Files\Git\bin\bash.exe", &login_args, &mut env);

        assert_eq!(env, vec![("CHERE_INVOKING".to_string(), "1".to_string())]);

        // Existing CHERE_INVOKING value is preserved without duplicating.
        let mut preset = vec![("chere_invoking".to_string(), "0".to_string())];

        ensure_git_bash_preserves_cwd("bash", &["-li".to_string()], &mut preset);

        assert_eq!(
            preset,
            vec![("chere_invoking".to_string(), "0".to_string())]
        );

        // Non-login bash and other shells are left untouched.
        let mut non_login = Vec::new();

        ensure_git_bash_preserves_cwd("bash.exe", &["-i".to_string()], &mut non_login);
        ensure_git_bash_preserves_cwd("pwsh.exe", &login_args, &mut non_login);

        assert!(non_login.is_empty());
    }
}
