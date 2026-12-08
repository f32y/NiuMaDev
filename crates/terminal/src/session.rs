use std::borrow::Cow;
use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use nmt_protocol::id::TerminalId;
use nmt_protocol::terminal::{
    TERMINAL_BLOCK_BUDGET_DEFAULT_BYTES, TERMINAL_KITTY_STORAGE_LIMIT_BYTES,
    TERMINAL_SCROLLBACK_DEFAULT_BYTES,
};
use parking_lot::{Mutex, RwLock};
use tokio::runtime::Handle as TokioHandle;
use tokio::sync::{mpsc, oneshot};

use crate::blocks::BlockStore;
use crate::frame::{FrameStore, PublishedFrame};
use crate::ghostty::{
    BlockReader, CursorShape, GhosttyTerminal, KeyInput, MouseEventInput, OptionAsAlt,
    PasteOutcome, TerminalInitConfig, TerminalModes, TerminalPalette, VtError, VtResult,
};
use crate::profiles::{ProfileCatalog, is_powershell_command};
use crate::pty::{
    AsyncPty, ProcessTree, PtySize, PtySpawnOptions, USES_CONPTY, resolve_cwd,
    resolve_default_shell, spawn_pty,
};
use crate::shell_integration::resolve_shell_integration;
use crate::termio::{TerminalEvent, Termio, TermioCmd, TermioInit, WakeHook};

/// Configuration for creating a `TerminalSession`.
#[derive(Clone)]
pub struct SessionConfig {
    pub shell: Option<String>,
    pub args: Vec<String>,
    pub cwd: Option<String>,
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
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            shell: None,
            args: Vec::new(),
            cwd: None,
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
        }
    }
}

struct SessionInner {
    cmd_tx: mpsc::UnboundedSender<TermioCmd>,
    frame_store: Arc<FrameStore>,
    block_store: Arc<RwLock<BlockStore>>,
    block_reader: BlockReader,
    vt_modes: Arc<AtomicU32>,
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
    ) -> io::Result<(Self, mpsc::UnboundedReceiver<TerminalEvent>)> {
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

        let spawn_opts = PtySpawnOptions {
            shell: shell.clone(),
            args,
            cwd: resolve_cwd(config.cwd.as_deref()),
            env,
            size: config.size,
            starting_title: config.starting_title.clone(),
            bootstrap,
        };

        let _guard = runtime.enter();
        let pty = spawn_pty(&spawn_opts)?;
        let powershell_compat = USES_CONPTY && is_powershell_command(&shell);

        Self::from_pty_inner(runtime, pty, shell, USES_CONPTY, powershell_compat, config)
    }

    /// Starts a `TerminalSession` backed by an arbitrary `AsyncPty` (such as `MockPty`).
    pub fn from_pty<P: AsyncPty>(
        runtime: &TokioHandle,
        pty: P,
        config: SessionConfig,
    ) -> io::Result<(Self, mpsc::UnboundedReceiver<TerminalEvent>)> {
        let shell = config
            .shell
            .clone()
            .unwrap_or_else(|| "mock-shell".to_string());

        Self::from_pty_inner(runtime, pty, shell, false, false, config)
    }

    fn from_pty_inner<P: AsyncPty>(
        runtime: &TokioHandle,
        pty: P,
        shell: String,
        uses_conpty: bool,
        powershell_compat: bool,
        config: SessionConfig,
    ) -> io::Result<(Self, mpsc::UnboundedReceiver<TerminalEvent>)> {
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
        let process_tree = pty.process_tree();

        let frame_store = Arc::new(FrameStore::new(PublishedFrame::empty(
            config.size.cols,
            config.size.rows,
            &config.palette,
        )));

        let block_store = Arc::new(RwLock::new(BlockStore::default()));
        let vt_modes = Arc::new(AtomicU32::new(ghostty.read_modes().bits()));

        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (event_tx, event_rx) = mpsc::unbounded_channel();

        let actor = Termio::new(TermioInit {
            pty,
            ghostty,
            frame_store: Arc::clone(&frame_store),
            block_store: Arc::clone(&block_store),
            vt_modes: Arc::clone(&vt_modes),
            cmd_rx,
            event_tx,
            wake: config.wake,
            command_blocks: config.command_blocks,
            powershell_compat,
            visible: config.visible,
        });

        runtime.spawn(actor.run());

        let session = Self {
            inner: Arc::new(SessionInner {
                cmd_tx,
                frame_store,
                block_store,
                block_reader,
                vt_modes,
                process_tree,
                shell,
                uses_conpty,
            }),
        };

        Ok((session, event_rx))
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

    pub fn block_store(&self) -> &Arc<RwLock<BlockStore>> {
        &self.inner.block_store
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

    pub fn total_blocks_bytes(&self) -> usize {
        self.inner.block_store.read().total_bytes()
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
            reply: None,
        });
    }

    pub async fn paste_text_checked(
        &self,
        text: String,
        from_clipboard: bool,
        allow_unsafe: bool,
    ) -> PasteOutcome {
        let (tx, rx) = oneshot::channel();

        if self
            .inner
            .cmd_tx
            .send(TermioCmd::Paste {
                text,
                from_clipboard,
                allow_unsafe,
                reply: Some(tx),
            })
            .is_err()
        {
            return PasteOutcome::Failed(VtError::IoError);
        }

        rx.await.unwrap_or(PasteOutcome::Failed(VtError::IoError))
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

    pub async fn query_screen_range(
        &self,
        start: (u16, u32),
        end: (u16, u32),
        rectangle: bool,
    ) -> VtResult<String> {
        let (tx, rx) = oneshot::channel();

        self.inner
            .cmd_tx
            .send(TermioCmd::QueryScreenRange {
                start,
                end,
                rectangle,
                reply: tx,
            })
            .map_err(|_| VtError::IoError)?;

        rx.await.unwrap_or(Err(VtError::IoError))
    }

    pub async fn query_plain_text(&self) -> VtResult<String> {
        let (tx, rx) = oneshot::channel();

        self.inner
            .cmd_tx
            .send(TermioCmd::QueryPlainText { reply: tx })
            .map_err(|_| VtError::IoError)?;

        rx.await.unwrap_or(Err(VtError::IoError))
    }

    pub fn shutdown(&self) {
        let _ = self.inner.cmd_tx.send(TermioCmd::Shutdown);
    }
}

/// Runtime registry of live `TerminalSession`s indexed by `TerminalId`, with
/// monotonic spawn tokens so cancelled/superseded spawns cannot leak PTYs.
pub struct TerminalRuntimeRegistry {
    runtime: TokioHandle,
    sessions: Mutex<HashMap<TerminalId, TerminalSession>>,
    spawn_tokens: Mutex<HashMap<TerminalId, u64>>,
    next_token: AtomicU64,
    profiles: ProfileCatalog,
}

impl TerminalRuntimeRegistry {
    pub fn new(runtime: TokioHandle) -> Self {
        Self {
            runtime,
            sessions: Mutex::new(HashMap::new()),
            spawn_tokens: Mutex::new(HashMap::new()),
            next_token: AtomicU64::new(1),
            profiles: ProfileCatalog::new(),
        }
    }

    pub fn profile_catalog(&self) -> &ProfileCatalog {
        &self.profiles
    }

    /// Reserves a monotonic spawn token for `id`. If `cancel_or_remove` or a
    /// newer spawn runs before `commit_session`, the earlier spawn is discarded.
    pub fn begin_spawn(&self, id: &TerminalId) -> u64 {
        let token = self.next_token.fetch_add(1, Ordering::Relaxed);

        self.spawn_tokens.lock().insert(id.clone(), token);

        token
    }

    /// Spawns a local PTY for `id` and inserts it if `token` is still current.
    /// If superseded or cancelled, the newly spawned session is shut down immediately.
    pub fn spawn_local_for(
        &self,
        id: TerminalId,
        token: u64,
        config: SessionConfig,
    ) -> io::Result<Option<(TerminalSession, mpsc::UnboundedReceiver<TerminalEvent>)>> {
        let (session, events) = TerminalSession::spawn_local(&self.runtime, config)?;

        let current = self.spawn_tokens.lock().get(&id).copied();

        if current != Some(token) {
            session.shutdown();

            return Ok(None);
        }

        if let Some(previous) = self.sessions.lock().insert(id, session.clone()) {
            previous.shutdown();
        }

        Ok(Some((session, events)))
    }

    pub fn insert_session(&self, id: TerminalId, session: TerminalSession) {
        if let Some(previous) = self.sessions.lock().insert(id, session) {
            previous.shutdown();
        }
    }

    pub fn get(&self, id: &TerminalId) -> Option<TerminalSession> {
        self.sessions.lock().get(id).cloned()
    }

    pub fn remove_and_shutdown(&self, id: &TerminalId) -> bool {
        self.spawn_tokens.lock().remove(id);

        if let Some(session) = self.sessions.lock().remove(id) {
            session.shutdown();

            true
        } else {
            false
        }
    }

    pub fn shutdown_all(&self) {
        self.spawn_tokens.lock().clear();

        let drained: Vec<TerminalSession> = self.sessions.lock().drain().map(|(_, s)| s).collect();

        for session in drained {
            session.shutdown();
        }
    }

    pub fn active_count(&self) -> usize {
        self.sessions.lock().len()
    }

    pub fn total_blocks_bytes(&self) -> usize {
        self.sessions
            .lock()
            .values()
            .map(TerminalSession::total_blocks_bytes)
            .sum()
    }
}
