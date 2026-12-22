use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::future::poll_fn;
use std::io::{self, ErrorKind};
use std::ops::Range;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use nmd_base::path::normalize_osc7_cwd;
use nmd_platform::blocking::run_blocking;
use tokio::sync::{mpsc, oneshot};
use tokio::task::yield_now;
use tokio::time::{Instant, sleep_until, timeout};
use tracing::{error, warn};

use crate::activity::{ActivityTracker, TYPING_ECHO_WINDOW};
use crate::blocks::{BlockEntry, BlockEvent, BlockMeta, BlockSnapshotStore, BlockStore};
use crate::frame::{FrameStore, PublishedFrame};
use crate::ghostty::{
    BlockHandle, BlockPlacement, ClipboardKind, CursorShape, GhosttyTerminal, ImageDelta, KeyInput,
    LiveScrollbackMode, MouseEventInput, OptionAsAlt, ProgressReport, TerminalModes,
    TerminalPalette, encode_focus, format_shell_command_for_input, mode,
};
use crate::osc133::{CommandCapture, CommandStart, PromptSniffer, SnifferMark};
#[cfg(windows)]
use crate::pty::PowerShellCompatibility;
use crate::pty::{AsyncPty, PtySize};

const READ_BUFFER_SIZE: usize = 64 * 1024;
const MAX_READ_BATCH: usize = 64 * 1024;
const MAX_WRITE_BATCH: usize = 64 * 1024;
const SNAPSHOT_MIN_INTERVAL: Duration = Duration::from_millis(8);
const OUTPUT_COALESCE_WINDOW: Duration = Duration::from_millis(1);
const CURSOR_OUTPUT_QUIET_DELAY: Duration = Duration::from_millis(50);
const SYNC_OUTPUT_TIMEOUT: Duration = Duration::from_millis(100);
const BLOCK_BOUNDARY_CLEAR: &[u8] = b"\x1b[2J\x1b[3J\x1b[H";

/// Optional UI wake hook invoked whenever a frame or event is published.
pub type WakeHook = Arc<dyn Fn() + Send + Sync>;

/// Events delivered from a running `Termio` actor to its host or UI consumer.
#[derive(Clone, Debug)]
pub enum TerminalEvent {
    FrameReady,
    TitleChanged(String),
    CwdChanged(String),
    BusyChanged(bool),
    Bell,
    ClipboardWrite(ClipboardKind, String),
    DesktopNotification { title: String, body: String },
    ProgressReport(ProgressReport),
    AltScreenChanged(bool),
    PromptBoundaryTrusted(bool),
    PromptStarted,
    CommandStarted(CommandStart),
    CommandFinished(CommandCapture),
    BlocksChanged,
    ImageDelta(ImageDelta),
    Exited(Option<i32>),
}

/// Commands accepted by the single-owner `Termio` actor.
pub(crate) enum TermioCmd {
    Input(Cow<'static, [u8]>),
    EncodeKey {
        input: KeyInput,
        option_as_alt: OptionAsAlt,
    },
    EncodeMouse {
        input: MouseEventInput,
    },
    Focus(bool),
    Paste {
        text: String,
        from_clipboard: bool,
        allow_unsafe: bool,
    },
    PasteCommand(String),
    Resize(PtySize),
    ScrollDelta(isize),
    ScrollTo(u64),
    ScrollToBottom,
    SetLiveScrollbackWindow(Option<Range<usize>>),
    SetVisible(bool),
    SetPalette(TerminalPalette),
    SetCursorShape(CursorShape),
    SetCommandBlocks(bool),
    Clear,
    Shutdown,
    ShutdownAck(oneshot::Sender<()>),
}

#[derive(Clone, Copy)]
struct ResizeInFlight {
    size: PtySize,
    grid_changed: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    Idle,
    Advanced,
    Shutdown,
}

#[derive(Clone, Copy)]
enum FlushReason {
    Output,
    Command,
    Exit,
}

/// Trailing-edge output coalescer with a 1ms quiet window bounded by the 8ms frame interval
/// so fragmented PTY/ConPTY writes (such as Git's split-line output) merge before capture
/// without starving continuous high-rate streaming.
#[derive(Default)]
struct OutputThrottle {
    last_snapshot_at: Option<Instant>,
    dirty_since: Option<Instant>,
    last_output_at: Option<Instant>,
}

impl OutputThrottle {
    fn on_output(&mut self, now: Instant) {
        self.dirty_since.get_or_insert(now);

        self.last_output_at = Some(now);
    }

    fn on_published(&mut self, now: Instant) {
        self.last_snapshot_at = Some(now);
        self.dirty_since = None;
        self.last_output_at = None;
    }

    fn deadline(&self, now: Instant) -> Instant {
        let min_interval = self.last_snapshot_at.map(|at| at + SNAPSHOT_MIN_INTERVAL);

        let Some(dirty_since) = self.dirty_since else {
            return min_interval.unwrap_or(now);
        };

        let last_output = self.last_output_at.unwrap_or(dirty_since);
        let coalesce = last_output + OUTPUT_COALESCE_WINDOW;
        let soft_target = min_interval.map_or(coalesce, |min_at| coalesce.max(min_at));

        let hard_cap = min_interval.map_or(dirty_since + SNAPSHOT_MIN_INTERVAL, |min_at| {
            min_at.max(dirty_since + SNAPSHOT_MIN_INTERVAL)
        });

        soft_target.min(hard_cap)
    }

    fn is_due(&self, now: Instant) -> bool {
        now >= self.deadline(now)
    }
}

/// Hides the cursor during active primary-screen output streams and restores it after
/// `CURSOR_OUTPUT_QUIET_DELAY` (50ms) of output silence, while preserving immediate
/// cursor visibility for interactive typing echo, TUIs, and OSC 133 prompts.
#[derive(Default)]
struct OutputCursorGuard {
    last_typing_input_at: Option<Instant>,
    hidden_until: Option<Instant>,
    suppressed_in_last_frame: bool,
}

impl OutputCursorGuard {
    /// Returns `true` when an output-suppressed cursor should be restored immediately.
    fn on_input(&mut self, bytes: &[u8], now: Instant) -> bool {
        if bytes.is_empty() {
            return false;
        }

        if bytes.iter().any(|&b| b == b'\r' || b == b'\n' || b == 0x03) {
            self.last_typing_input_at = None;

            return false;
        }

        self.last_typing_input_at = Some(now);
        self.hidden_until = None;

        self.suppressed_in_last_frame
    }

    fn on_output(
        &mut self,
        bytes_len: usize,
        semantic_idle_in_chunk: bool,
        alt_screen: bool,
        now: Instant,
    ) {
        if semantic_idle_in_chunk || alt_screen {
            self.hidden_until = None;

            return;
        }

        if bytes_len == 0 {
            return;
        }

        let in_typing_echo = self
            .last_typing_input_at
            .is_some_and(|at| now.saturating_duration_since(at) <= TYPING_ECHO_WINDOW);

        if !in_typing_echo {
            self.hidden_until = Some(now + CURSOR_OUTPUT_QUIET_DELAY);
        }
    }

    fn on_alt_screen_changed(&mut self, alt_screen: bool) {
        if alt_screen {
            self.hidden_until = None;
        }
    }

    fn on_exit(&mut self) {
        self.hidden_until = None;
    }

    fn should_hide(&mut self, now: Instant, app_controls_cursor: bool) -> bool {
        if app_controls_cursor {
            self.hidden_until = None;

            return false;
        }

        match self.hidden_until {
            Some(until) if now < until => true,
            Some(_) => {
                self.hidden_until = None;

                false
            }
            None => false,
        }
    }

    fn record_frame(&mut self, suppressed: bool) {
        self.suppressed_in_last_frame = suppressed;
    }

    fn suppressed_in_last_frame(&self) -> bool {
        self.suppressed_in_last_frame
    }

    fn restore_deadline(&self, visible: bool) -> Option<Instant> {
        if !visible || !self.suppressed_in_last_frame {
            return None;
        }

        self.hidden_until
    }

    /// Returns `true` when the quiet window elapsed and the last published frame had its
    /// cursor suppressed, indicating a restore frame should be emitted.
    fn on_tick(&mut self, now: Instant) -> bool {
        if self.hidden_until.is_some_and(|until| now >= until) {
            self.hidden_until = None;

            return self.suppressed_in_last_frame;
        }

        false
    }
}

#[derive(Default)]
struct PtyWriteQueue {
    queue: VecDeque<Cow<'static, [u8]>>,
    current: Option<(Cow<'static, [u8]>, usize)>,
}

impl PtyWriteQueue {
    fn push(&mut self, bytes: Cow<'static, [u8]>) {
        if !bytes.is_empty() {
            self.queue.push_back(bytes);
        }
    }

    fn needs_write(&self) -> bool {
        self.current.is_some() || !self.queue.is_empty()
    }

    fn write_to(&mut self, pty: &mut impl AsyncPty, cx: &mut Context<'_>) -> io::Result<usize> {
        let mut written = 0usize;

        if self.current.is_none() {
            self.current = self.queue.pop_front().map(|buf| (buf, 0));
        }

        while let Some((buf, mut offset)) = self.current.take() {
            loop {
                if offset >= buf.len() {
                    break;
                }

                if written >= MAX_WRITE_BATCH {
                    self.current = Some((buf, offset));

                    return Ok(written);
                }

                let remaining = &buf[offset..];
                let slice = &remaining[..remaining.len().min(MAX_WRITE_BATCH - written)];

                match pty.poll_write(cx, slice) {
                    Poll::Ready(Ok(0)) => {
                        self.current = Some((buf, offset));

                        return Err(ErrorKind::WriteZero.into());
                    }
                    Poll::Ready(Ok(n)) => {
                        offset += n;
                        written += n;
                    }
                    Poll::Ready(Err(error)) => {
                        self.current = Some((buf, offset));

                        return Err(error);
                    }
                    Poll::Pending => {
                        self.current = Some((buf, offset));

                        return Ok(written);
                    }
                }
            }

            self.current = self.queue.pop_front().map(|buf| (buf, 0));
        }

        Ok(written)
    }
}

pub(crate) struct TermioInit<P: AsyncPty> {
    pub pty: P,
    pub ghostty: GhosttyTerminal,
    pub frame_store: Arc<FrameStore>,
    pub block_snapshots: Arc<BlockSnapshotStore>,
    pub vt_modes: Arc<AtomicU32>,
    pub cmd_rx: mpsc::UnboundedReceiver<TermioCmd>,
    pub event_tx: mpsc::UnboundedSender<TerminalEvent>,
    pub wake: Option<WakeHook>,
    pub suppress_frame_ready_events: bool,
    pub command_blocks: bool,
    #[cfg(windows)]
    pub powershell_compat: bool,
    pub visible: bool,
}

/// Single-owner async Tokio actor driving PTY I/O, libghostty-vt parsing,
/// OSC 133 block freezing, activity tracking, and frame publication.
pub(crate) struct Termio<P: AsyncPty> {
    pty: P,
    ghostty: GhosttyTerminal,
    frame_store: Arc<FrameStore>,
    block_store: BlockStore,
    block_snapshots: Arc<BlockSnapshotStore>,
    vt_modes: Arc<AtomicU32>,
    cmd_rx: mpsc::UnboundedReceiver<TermioCmd>,
    event_tx: mpsc::UnboundedSender<TerminalEvent>,
    wake: Option<WakeHook>,
    suppress_frame_ready_events: bool,
    pending_commands: VecDeque<(TermioCmd, Option<Instant>)>,
    pending_resize: Option<ResizeInFlight>,
    #[cfg(windows)]
    ps_compat: PowerShellCompatibility,
    sniffer: PromptSniffer,
    activity: ActivityTracker,
    launch_cwd: Option<PathBuf>,
    command_blocks: bool,
    live_scrollback_window: Option<Range<usize>>,
    visible: bool,
    mark_seq: u64,
    content_version: u64,
    theme_revision: u64,
    prev_alt_screen: bool,
    output_throttle: OutputThrottle,
    cursor_guard: OutputCursorGuard,
    snapshot_pending: bool,
    sync_output_started_at: Option<Instant>,
    capture_failed: bool,
    child_exited: bool,
    exit_code: Option<i32>,
    shutdown_acks: Vec<oneshot::Sender<()>>,
}

impl<P: AsyncPty> Termio<P> {
    pub(crate) fn new(init: TermioInit<P>) -> Self {
        let initial_modes = init.ghostty.read_modes();

        init.vt_modes.store(initial_modes.bits(), Ordering::Relaxed);

        Self {
            pty: init.pty,
            ghostty: init.ghostty,
            frame_store: init.frame_store,
            block_store: BlockStore::default(),
            block_snapshots: init.block_snapshots,
            vt_modes: init.vt_modes,
            cmd_rx: init.cmd_rx,
            event_tx: init.event_tx,
            wake: init.wake,
            suppress_frame_ready_events: init.suppress_frame_ready_events,
            pending_commands: VecDeque::new(),
            pending_resize: None,
            #[cfg(windows)]
            ps_compat: PowerShellCompatibility::new(init.powershell_compat),
            sniffer: PromptSniffer::default(),
            activity: ActivityTracker::new(Instant::now()),
            launch_cwd: None,
            command_blocks: init.command_blocks,
            live_scrollback_window: None,
            visible: init.visible,
            mark_seq: 0,
            content_version: 0,
            theme_revision: 0,
            prev_alt_screen: false,
            output_throttle: OutputThrottle::default(),
            cursor_guard: OutputCursorGuard::default(),
            snapshot_pending: false,
            sync_output_started_at: None,
            capture_failed: false,
            child_exited: false,
            exit_code: None,
            shutdown_acks: Vec::new(),
        }
    }

    pub(crate) async fn run(mut self) {
        let mut writes = PtyWriteQueue::default();
        let mut buf = vec![0u8; READ_BUFFER_SIZE];
        let mut timer = pin!(sleep_until(Instant::now()));
        let mut requested_shutdown = false;

        loop {
            let deadline = self
                .pending_snapshot_deadline()
                .into_iter()
                .chain(self.cursor_guard.restore_deadline(self.visible))
                .chain(self.pending_input_deadline())
                .chain(self.activity.idle_deadline())
                .min();

            if let Some(target) = deadline
                && timer.deadline() != target
            {
                timer.as_mut().reset(target);
            }

            let step = tokio::select! {
                biased;
                result = poll_fn(|cx| self.poll_io(&mut writes, &mut buf, cx)) => result,
                () = &mut timer, if deadline.is_some() => {
                    let now = Instant::now();

                    self.activity.on_tick(now);
                    self.emit_busy_if_changed();

                    let restore_cursor = self.cursor_guard.on_tick(now);

                    if self.snapshot_pending {
                        let _ = self.flush_engine_state(FlushReason::Output);
                    } else if restore_cursor {
                        self.restore_cursor_if_visible();
                    }

                    Ok(true)
                }
            };

            match step {
                Ok(true) => {}
                Ok(false) => {
                    if !self.child_exited {
                        requested_shutdown = true;
                    }

                    break;
                }
                Err(error) => {
                    if error.kind() != ErrorKind::BrokenPipe {
                        error!("terminal PTY I/O failed: {error}");
                    }

                    break;
                }
            }

            yield_now().await;
        }

        // When the output pipe closes ahead of the exit notification, wait briefly
        // for the child handle so `Exited(Some(code))` reports the real exit status.
        if !requested_shutdown
            && !self.child_exited
            && let Ok(code) = timeout(
                Duration::from_millis(500),
                poll_fn(|cx| self.pty.poll_exit(cx)),
            )
            .await
        {
            self.child_exited = true;
            self.exit_code = code;
        }

        // Publish final screen state before waiting on ConPTY close.
        self.flush_pending_on_exit();
        self.activity.on_exit();
        self.emit_busy_if_changed();

        self.emit(TerminalEvent::Exited(self.exit_code));

        // Drain output while poll_shutdown runs so a full output pipe cannot stall ConPTY close.
        if let Err(error) = poll_fn(|cx| {
            let completion = self.pty.poll_shutdown(cx);

            if completion.is_pending()
                && self
                    .pty_read(&mut writes, &mut buf, cx)
                    .is_ok_and(|read| read != 0)
            {
                cx.waker().wake_by_ref();
            }

            completion
        })
        .await
        {
            warn!("PTY shutdown control work failed: {error}");
        }

        // Drop GhosttyTerminal off the async executor so freeing large BlockSets
        // and draining any short-lived BlockRefs never stalls Tokio worker threads.
        let ghostty = self.ghostty;

        let _ = run_blocking(move || drop(ghostty)).await;

        for ack in self.shutdown_acks {
            let _ = ack.send(());
        }
    }

    fn poll_io(
        &mut self,
        writes: &mut PtyWriteQueue,
        buf: &mut [u8],
        cx: &mut Context<'_>,
    ) -> Poll<io::Result<bool>> {
        let mut advanced = false;

        match self.drain_commands(writes, cx) {
            Step::Shutdown => return Poll::Ready(Ok(false)),
            Step::Advanced => advanced = true,
            Step::Idle => {}
        }

        let read = self.pty_read(writes, buf, cx)?;
        let written = writes.write_to(&mut self.pty, cx)?;

        match self.process_pending_commands(writes, cx) {
            Step::Shutdown => return Poll::Ready(Ok(false)),
            Step::Advanced => advanced = true,
            Step::Idle => {}
        }

        if !self.child_exited
            && let Poll::Ready(code) = self.pty.poll_exit(cx)
        {
            self.child_exited = true;
            self.exit_code = code;
        }

        if self.child_exited && read < MAX_READ_BATCH {
            return Poll::Ready(Ok(false));
        }

        if advanced || read != 0 || written != 0 {
            Poll::Ready(Ok(true))
        } else {
            Poll::Pending
        }
    }

    fn pty_read(
        &mut self,
        writes: &mut PtyWriteQueue,
        buf: &mut [u8],
        cx: &mut Context<'_>,
    ) -> io::Result<usize> {
        let mut processed = 0usize;

        loop {
            let read = match self.pty.poll_read(cx, buf) {
                Poll::Ready(result) => result,
                Poll::Pending => Ok(0),
            };

            match read {
                Ok(0) => break,
                Ok(count) => {
                    let now = Instant::now();

                    self.on_pty_chunk(&buf[..count], now);
                    self.output_throttle.on_output(now);

                    self.snapshot_pending = true;
                    self.content_version = self.content_version.wrapping_add(1);
                    processed += count;

                    if processed >= MAX_READ_BATCH {
                        break;
                    }
                }
                Err(error) => return Err(error),
            }
        }

        let responses = self.ghostty.take_pty_writes();

        if !responses.is_empty() {
            writes.push(Cow::Owned(responses));
        }

        if processed == 0 && !self.snapshot_pending {
            return Ok(0);
        }

        self.flush_engine_state(FlushReason::Output)?;

        Ok(processed)
    }

    fn on_pty_chunk(&mut self, input: &[u8], now: Instant) {
        let prev_history_epoch = self.block_store.history_epoch();
        let engine_cell = RefCell::new(&mut self.ghostty);
        let launch_cwd = &mut self.launch_cwd;
        let mark_seq = &mut self.mark_seq;
        let command_blocks = self.command_blocks;
        let block_store = &mut self.block_store;
        let block_snapshots = &self.block_snapshots;
        let event_tx = &self.event_tx;
        let activity = &mut self.activity;

        let mut semantic_idle_in_chunk = false;

        self.sniffer.feed_hooked(
            input,
            |_, _, seg| {
                engine_cell.borrow_mut().write_vt(seg);
            },
            |mark| {
                if matches!(mark.sub, b'A' | b'B' | b'D') {
                    semantic_idle_in_chunk = true;

                    activity.on_semantic_idle();
                } else if mark.sub == b'C' {
                    activity.on_semantic_busy();
                }

                apply_sniffer_mark(
                    &engine_cell,
                    launch_cwd,
                    mark_seq,
                    block_store,
                    block_snapshots,
                    event_tx,
                    command_blocks,
                    mark,
                );
            },
        );

        if self.block_store.history_epoch() != prev_history_epoch {
            self.live_scrollback_window = None;
        }

        if let Some(trusted) = self.sniffer.take_boundary_trust_changed() {
            self.emit(TerminalEvent::PromptBoundaryTrusted(trusted));
        }

        let alt_screen = self.ghostty.mode(mode::ALT_SCREEN);

        self.activity
            .on_output(input.len(), semantic_idle_in_chunk, now);

        self.cursor_guard
            .on_output(input.len(), semantic_idle_in_chunk, alt_screen, now);

        self.emit_busy_if_changed();
    }

    fn flush_engine_state(&mut self, reason: FlushReason) -> io::Result<()> {
        let now = Instant::now();

        let capture_due = match reason {
            FlushReason::Command | FlushReason::Exit => true,
            FlushReason::Output => self.visible && self.output_throttle.is_due(now),
        };

        let pwd = self.ghostty.take_pwd_change();
        let bell = self.ghostty.take_bell();
        let clipboard_writes = self.ghostty.take_clipboard_writes();
        let notifications = self.ghostty.take_notifications();
        let progress = self.ghostty.take_progress_report();
        let title = self.ghostty.take_title_change();
        let vt_modes = self.ghostty.read_modes();

        if let Some(report) = progress {
            self.activity.on_progress(report.state);
            self.emit_busy_if_changed();

            self.emit(TerminalEvent::ProgressReport(report));
        }

        let sync_timed_out = self
            .sync_output_started_at
            .is_some_and(|started| started.elapsed() >= SYNC_OUTPUT_TIMEOUT);

        if sync_timed_out && self.ghostty.mode(mode::SYNC_OUTPUT) {
            self.ghostty.write_vt(b"\x1b[?2026l");
        }

        let sync_output = self.ghostty.mode(mode::SYNC_OUTPUT);
        let sync_finished = self.sync_output_started_at.is_some() && !sync_output;

        if let Some(raw_cwd) = pwd {
            let cwd = normalize_osc7_cwd(&raw_cwd);

            if !cwd.is_empty() {
                self.emit(TerminalEvent::CwdChanged(cwd));
            }
        }

        if bell > 0 {
            self.emit(TerminalEvent::Bell);
        }

        for (kind, text) in clipboard_writes {
            self.emit(TerminalEvent::ClipboardWrite(kind, text));
        }

        for (notif_title, body) in notifications {
            self.emit(TerminalEvent::DesktopNotification {
                title: notif_title,
                body,
            });
        }

        if let Some(next_title) = title {
            self.emit(TerminalEvent::TitleChanged(next_title));
        }

        self.vt_modes.store(vt_modes.bits(), Ordering::Relaxed);

        if sync_output {
            self.sync_output_started_at.get_or_insert_with(Instant::now);
        } else {
            self.sync_output_started_at = None;
        }

        let alt_screen = vt_modes.contains(TerminalModes::ALT_SCREEN);

        if alt_screen != self.prev_alt_screen {
            self.prev_alt_screen = alt_screen;

            self.cursor_guard.on_alt_screen_changed(alt_screen);

            self.emit(TerminalEvent::AltScreenChanged(alt_screen));
        }

        if !(capture_due || sync_finished) || sync_output {
            self.snapshot_pending = true;

            return Ok(());
        }

        let live_scrollback_mode = if !alt_screen && self.block_list_enabled() {
            LiveScrollbackMode::Enabled {
                requested_window: self.live_scrollback_window.clone(),
            }
        } else {
            LiveScrollbackMode::Disabled
        };

        match self.ghostty.extract_frame(&live_scrollback_mode) {
            Ok(mut extracted) => {
                // Primary-screen TUIs such as agy redraw status lines while keeping a
                // live input cursor. Bracketed paste alone is also common in shells.
                let app_controls_cursor = alt_screen
                    || vt_modes.contains(
                        TerminalModes::BRACKETED_PASTE | TerminalModes::DISAMBIGUATE_ESC_CODES,
                    );

                let suppress_cursor = self.cursor_guard.should_hide(now, app_controls_cursor);

                let suppressed_by_output = if self.ghostty.progress_active() {
                    extracted.cursor.visible = false;

                    false
                } else if suppress_cursor && extracted.cursor.visible {
                    extracted.cursor.visible = false;

                    true
                } else {
                    false
                };

                self.cursor_guard.record_frame(suppressed_by_output);

                let image_delta = self.ghostty.take_image_deltas(&extracted.placements);

                if !image_delta.is_empty() {
                    self.emit(TerminalEvent::ImageDelta(image_delta));
                }

                let frame = Arc::new(PublishedFrame {
                    revision: self.content_version,
                    theme_revision: self.theme_revision,
                    cols: self.ghostty.cols(),
                    rows: self.ghostty.rows(),
                    viewport_top: self.ghostty.viewport_top_screen(),
                    rows_data: extracted.rows,
                    live_scrollback: extracted.live_scrollback,
                    cursor: extracted.cursor,
                    colors: extracted.colors,
                    scrollbar: extracted.scrollbar,
                    placements: extracted.placements,
                    palette: extracted.palette,
                    title: self.ghostty.title(),
                    cwd: self
                        .ghostty
                        .current_directory()
                        .map(|path| path.to_string_lossy().into_owned()),
                    alt_screen,
                    modes: vt_modes,
                });

                self.frame_store.publish(frame);

                self.capture_failed = false;

                self.output_throttle.on_published(Instant::now());

                self.snapshot_pending = false;

                self.emit(TerminalEvent::FrameReady);
            }
            Err(error) => {
                if !self.capture_failed {
                    warn!("failed to capture terminal frame: {error}");
                    self.capture_failed = true;
                }
            }
        }

        Ok(())
    }

    fn drain_commands(&mut self, writes: &mut PtyWriteQueue, cx: &mut Context<'_>) -> Step {
        let mut step = Step::Idle;

        for _ in 0..64 {
            let Poll::Ready(Some(cmd)) = self.cmd_rx.poll_recv(cx) else {
                break;
            };

            step = Step::Advanced;

            match cmd {
                TermioCmd::Shutdown => return Step::Shutdown,
                TermioCmd::Resize(size) => {
                    if let Some((TermioCmd::Resize(prev), _)) = self.pending_commands.back_mut() {
                        *prev = size;
                    } else {
                        self.pending_commands
                            .push_back((TermioCmd::Resize(size), None));
                    }
                }
                TermioCmd::ScrollDelta(delta) => {
                    if let Some((TermioCmd::ScrollDelta(prev), _)) =
                        self.pending_commands.back_mut()
                    {
                        *prev = prev.saturating_add(delta);
                    } else {
                        self.pending_commands
                            .push_back((TermioCmd::ScrollDelta(delta), None));
                    }
                }
                TermioCmd::ScrollTo(offset) => {
                    if let Some((TermioCmd::ScrollTo(prev), _)) = self.pending_commands.back_mut() {
                        *prev = offset;
                    } else {
                        self.pending_commands
                            .push_back((TermioCmd::ScrollTo(offset), None));
                    }
                }
                TermioCmd::ScrollToBottom => {
                    if !matches!(
                        self.pending_commands.back(),
                        Some((TermioCmd::ScrollToBottom, _))
                    ) {
                        self.pending_commands
                            .push_back((TermioCmd::ScrollToBottom, None));
                    }
                }
                TermioCmd::SetLiveScrollbackWindow(window) => {
                    if let Some((TermioCmd::SetLiveScrollbackWindow(prev), _)) =
                        self.pending_commands.back_mut()
                    {
                        *prev = window;
                    } else {
                        self.pending_commands
                            .push_back((TermioCmd::SetLiveScrollbackWindow(window), None));
                    }
                }
                TermioCmd::Input(bytes) => {
                    #[cfg(windows)]
                    let limit = self.ps_compat.input_limit(Instant::now());

                    #[cfg(not(windows))]
                    let limit = None;

                    self.pending_commands
                        .push_back((TermioCmd::Input(bytes), limit));
                }
                other => self.pending_commands.push_back((other, None)),
            }
        }

        match self.process_pending_commands(writes, cx) {
            Step::Idle => step,
            processed => processed,
        }
    }

    fn process_pending_commands(
        &mut self,
        writes: &mut PtyWriteQueue,
        cx: &mut Context<'_>,
    ) -> Step {
        let mut step = Step::Idle;

        for _ in 0..64 {
            if let Some(in_flight) = self.pending_resize {
                match self.pty.poll_resize(cx, in_flight.size) {
                    Poll::Pending => return step,
                    Poll::Ready(Err(error)) => warn!("PTY resize failed: {error}"),
                    Poll::Ready(Ok(())) => {}
                }

                self.pending_resize = None;
                step = Step::Advanced;

                #[cfg(windows)]
                if self.ghostty.mode(mode::ALT_SCREEN) {
                    self.ps_compat.clear_resize();
                } else if in_flight.grid_changed {
                    self.ps_compat.resized(Instant::now());
                }

                #[cfg(not(windows))]
                let _ = in_flight.grid_changed;
            }

            if self
                .pending_input_deadline()
                .is_some_and(|deadline| deadline > Instant::now())
            {
                return step;
            }

            if matches!(
                self.pending_commands.front(),
                Some((TermioCmd::Resize(_), _))
            ) {
                if writes.needs_write() {
                    return step;
                }

                match self.pty.poll_flush(cx) {
                    Poll::Ready(Ok(())) => {}
                    Poll::Pending => return step,
                    Poll::Ready(Err(error)) => {
                        error!("failed to flush PTY writes before resize: {error}");

                        return Step::Shutdown;
                    }
                }
            }

            let Some((cmd, _)) = self.pending_commands.pop_front() else {
                return step;
            };

            step = Step::Advanced;

            match cmd {
                TermioCmd::Input(bytes) => {
                    self.record_user_input(&bytes);
                    writes.push(bytes);
                }
                TermioCmd::EncodeKey {
                    input,
                    option_as_alt,
                } => {
                    if let Some(encoded) = self.ghostty.encode_key(option_as_alt, &input) {
                        self.record_user_input(&encoded);
                        writes.push(Cow::Owned(encoded));
                    }
                }
                TermioCmd::EncodeMouse { input } => {
                    if let Some(encoded) = self.ghostty.encode_mouse(input) {
                        writes.push(Cow::Owned(encoded));
                    }
                }
                TermioCmd::Focus(focused) => {
                    if !focused {
                        self.ghostty.reset_mouse_encoder();
                    }

                    if self.ghostty.mode(mode::FOCUS_EVENT) {
                        writes.push(Cow::Owned(encode_focus(focused)));
                    }
                }
                TermioCmd::Paste {
                    text,
                    from_clipboard,
                    allow_unsafe,
                } => {
                    let _ = self.ghostty.paste(&text, from_clipboard, allow_unsafe);
                    let encoded = self.ghostty.take_pty_writes();

                    if !encoded.is_empty() {
                        self.record_user_input(&encoded);
                        writes.push(Cow::Owned(encoded));
                    }
                }
                TermioCmd::PasteCommand(command) => {
                    let bracketed = self.ghostty.mode(mode::BRACKETED_PASTE);
                    let formatted = format_shell_command_for_input(&command, bracketed);

                    if !formatted.is_empty() {
                        self.record_user_input(&formatted);
                        writes.push(Cow::Owned(formatted));
                    }
                }
                TermioCmd::Resize(size) => {
                    let grid_changed = self.on_resize(size);

                    self.activity.on_resize(Instant::now());

                    self.pending_resize = Some(ResizeInFlight { size, grid_changed });
                }
                TermioCmd::ScrollDelta(delta) => {
                    self.ghostty.scroll_viewport_delta(delta);
                    self.publish_command();
                }
                TermioCmd::ScrollTo(target) => {
                    let sb = self.ghostty.scrollbar();
                    let clamped = target.min(sb.total.saturating_sub(sb.len));

                    let delta = (i128::from(clamped) - i128::from(sb.offset))
                        .clamp(isize::MIN as i128, isize::MAX as i128)
                        as isize;

                    self.ghostty.scroll_viewport_delta(delta);
                    self.publish_command();
                }
                TermioCmd::ScrollToBottom => {
                    self.ghostty.scroll_viewport_bottom();
                    self.publish_command();
                }
                TermioCmd::SetLiveScrollbackWindow(window) => {
                    if self.live_scrollback_window != window {
                        self.live_scrollback_window = window;

                        if !self.ghostty.mode(mode::ALT_SCREEN) && self.block_list_enabled() {
                            self.publish_command();
                        }
                    }
                }
                TermioCmd::SetVisible(visible) => {
                    let became_visible = !self.visible && visible;

                    self.visible = visible;

                    if became_visible
                        && (self.snapshot_pending || self.cursor_guard.suppressed_in_last_frame())
                    {
                        let _ = self.flush_engine_state(FlushReason::Command);
                    }
                }
                TermioCmd::SetPalette(palette) => {
                    self.ghostty.set_palette(&palette);

                    self.theme_revision = self.theme_revision.wrapping_add(1);

                    self.publish_command();
                }
                TermioCmd::SetCursorShape(shape) => {
                    if self.ghostty.set_default_cursor_shape(shape).is_ok() {
                        self.publish_command();
                    }
                }
                TermioCmd::SetCommandBlocks(enabled) => {
                    if self.command_blocks != enabled {
                        self.command_blocks = enabled;

                        if enabled && !self.ghostty.mode(mode::ALT_SCREEN) {
                            self.ghostty.scroll_viewport_bottom();
                        } else if !enabled && self.block_store.is_empty() {
                            self.live_scrollback_window = None;
                        }

                        self.publish_command();
                    }
                }
                TermioCmd::Clear => {
                    self.live_scrollback_window = None;

                    if self.command_blocks && !self.ghostty.mode(mode::ALT_SCREEN) {
                        self.ghostty.clear_blocks();
                        self.ghostty.write_vt(BLOCK_BOUNDARY_CLEAR);

                        self.block_store.apply([BlockEvent::HistoryCleared]);
                        self.block_snapshots.publish(self.block_store.snapshot());

                        self.emit(TerminalEvent::BlocksChanged);
                    }

                    writes.push(Cow::Borrowed(b"\x0c"));
                    self.publish_command();
                }
                TermioCmd::Shutdown => return Step::Shutdown,
                TermioCmd::ShutdownAck(tx) => {
                    self.shutdown_acks.push(tx);

                    return Step::Shutdown;
                }
            }
        }

        step
    }

    fn on_resize(&mut self, size: PtySize) -> bool {
        let cols = size.cols.max(1);
        let rows = size.rows.max(1);
        let grid_changed = self.ghostty.cols() != cols || self.ghostty.rows() != rows;
        let cell_w = u32::from(size.cell_width.max(1));
        let cell_h = u32::from(size.cell_height.max(1));

        if let Err(error) = self.ghostty.resize(cols, rows, cell_w, cell_h) {
            warn!("engine resize failed: {error}");
        }

        if self.command_blocks && self.ghostty.block_count() > 0 {
            let live = collect_live_blocks(&mut self.ghostty);
            let total_bytes = self.ghostty.blocks_bytes();

            self.block_store
                .apply([BlockEvent::Synced { live, total_bytes }]);

            self.block_snapshots.publish(self.block_store.snapshot());

            self.emit(TerminalEvent::BlocksChanged);
        }

        self.publish_command();

        grid_changed
    }

    fn block_list_enabled(&self) -> bool {
        self.command_blocks || !self.block_store.is_empty()
    }

    fn record_user_input(&mut self, bytes: &[u8]) {
        let now = Instant::now();

        self.activity.on_input(bytes, now);

        if self.cursor_guard.on_input(bytes, now) {
            self.restore_cursor_if_visible();
        }
    }

    fn restore_cursor_if_visible(&mut self) {
        if self.visible {
            self.publish_command();
        } else {
            self.content_version = self.content_version.wrapping_add(1);
            self.snapshot_pending = true;
        }
    }

    fn publish_command(&mut self) {
        self.content_version = self.content_version.wrapping_add(1);
        self.snapshot_pending = true;

        if let Err(error) = self.flush_engine_state(FlushReason::Command) {
            warn!("failed to publish terminal command frame: {error}");
        }
    }

    fn pending_snapshot_deadline(&self) -> Option<Instant> {
        if !self.snapshot_pending || !self.visible {
            return None;
        }

        Some(match self.sync_output_started_at {
            Some(started) => started + SYNC_OUTPUT_TIMEOUT,
            None => self.output_throttle.deadline(Instant::now()),
        })
    }

    fn pending_input_deadline(&self) -> Option<Instant> {
        #[cfg(not(windows))]
        {
            None
        }

        #[cfg(windows)]
        {
            if self.pending_resize.is_some() {
                return None;
            }

            let (TermioCmd::Input(bytes), limit) = self.pending_commands.front()? else {
                return None;
            };

            if bytes.is_empty() {
                return None;
            }

            let deadline = self.ps_compat.deadline(*limit)?;

            (!self.ghostty.mode(mode::ALT_SCREEN)).then_some(deadline)
        }
    }

    fn flush_pending_on_exit(&mut self) {
        self.cursor_guard.on_exit();

        if !self.snapshot_pending && !self.cursor_guard.suppressed_in_last_frame() {
            return;
        }

        if self.ghostty.mode(mode::SYNC_OUTPUT) {
            self.ghostty.write_vt(b"\x1b[?2026l");
        }

        let _ = self.flush_engine_state(FlushReason::Exit);
    }

    fn emit_busy_if_changed(&mut self) {
        if let Some(busy) = self.activity.take_busy_change() {
            self.emit(TerminalEvent::BusyChanged(busy));
        }
    }

    fn emit(&self, event: TerminalEvent) {
        let is_frame = matches!(event, TerminalEvent::FrameReady);

        if is_frame && let Some(wake) = &self.wake {
            wake();

            if self.suppress_frame_ready_events {
                return;
            }
        }

        let _ = self.event_tx.send(event);
    }
}

fn collect_live_blocks(
    engine: &mut GhosttyTerminal,
) -> Vec<(BlockHandle, usize, Vec<BlockPlacement>)> {
    let count = engine.block_count();

    let mut live = Vec::with_capacity(count);

    for index in 0..count {
        if let Some(handle) = engine.block_at(index) {
            let rows = engine.block_row_count(handle).unwrap_or(0);
            let placements = engine.block_placements(handle);

            live.push((handle, rows, placements));
        }
    }

    live
}

#[allow(clippy::too_many_arguments)]
fn apply_sniffer_mark(
    engine_cell: &RefCell<&mut GhosttyTerminal>,
    launch_cwd: &mut Option<PathBuf>,
    mark_seq: &mut u64,
    block_store: &mut BlockStore,
    block_snapshots: &Arc<BlockSnapshotStore>,
    event_tx: &mpsc::UnboundedSender<TerminalEvent>,
    command_blocks: bool,
    mut mark: SnifferMark<'_>,
) {
    let send = |event: TerminalEvent| {
        let _ = event_tx.send(event);
    };

    let mut blocks_dirty = false;

    engine_cell.borrow_mut().write_vt(mark.bytes);

    if mark.prompt_started && mark.trusted {
        *mark_seq += 1;

        send(TerminalEvent::PromptStarted);
    }

    if let Some(mut start) = mark.command_started.take() {
        let cwd = engine_cell.borrow().current_directory();

        start.seq = *mark_seq;
        start.cwd = cwd.clone();
        *launch_cwd = cwd;

        block_store.set_active_command(Some(start.clone()));

        blocks_dirty = true;

        send(TerminalEvent::CommandStarted(start));
    }

    if let Some(mut cmd) = mark.command_finished.take() {
        let cwd = launch_cwd.take();

        cmd.seq = *mark_seq;
        cmd.cwd = cwd;

        let in_alt_screen = engine_cell.borrow().mode(mode::ALT_SCREEN);

        if mark.trusted && !in_alt_screen && command_blocks {
            let mut engine = engine_cell.borrow_mut();

            match engine.finish_block() {
                Ok(Some(handle)) => {
                    let rows = engine.block_row_count(handle).unwrap_or(0);
                    let placements = engine.block_placements(handle);

                    let entry = BlockEntry {
                        seq: *mark_seq,
                        handle,
                        rows,
                        meta: BlockMeta {
                            command: cmd.command.clone(),
                            cwd: cmd
                                .cwd
                                .as_ref()
                                .map(|path| path.to_string_lossy().into_owned()),
                            exit_code: cmd.exit_code,
                            started_at: Some(cmd.started_at),
                            ended_at: Some(cmd.ended_at),
                        },
                        placements,
                    };

                    let live = collect_live_blocks(&mut engine);
                    let total_bytes = engine.blocks_bytes();

                    block_store.apply([
                        BlockEvent::Frozen { entry },
                        BlockEvent::Synced { live, total_bytes },
                    ]);

                    block_snapshots.publish(block_store.snapshot());

                    blocks_dirty = false;

                    send(TerminalEvent::BlocksChanged);
                }
                Ok(None) => {
                    block_store.set_active_command(None);

                    blocks_dirty = true;
                }
                Err(error) => {
                    warn!("finish_block failed: {error}");

                    block_store.set_active_command(None);

                    blocks_dirty = true;
                }
            }

            engine.write_vt(BLOCK_BOUNDARY_CLEAR);
        } else {
            block_store.set_active_command(None);

            blocks_dirty = true;
        }

        send(TerminalEvent::CommandFinished(cmd));
    }

    if mark.history_cleared && mark.trusted && command_blocks {
        let in_alt_screen = engine_cell.borrow().mode(mode::ALT_SCREEN);

        if !in_alt_screen {
            let mut engine = engine_cell.borrow_mut();

            engine.write_vt(BLOCK_BOUNDARY_CLEAR);
            engine.clear_blocks();

            drop(engine);

            block_store.apply([BlockEvent::HistoryCleared]);
            block_snapshots.publish(block_store.snapshot());

            blocks_dirty = false;

            send(TerminalEvent::BlocksChanged);
        }
    }

    if blocks_dirty {
        block_snapshots.publish(block_store.snapshot());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_throttle_coalesces_fragmented_writes_within_1ms_and_caps_at_8ms() {
        let t0 = Instant::now();

        let mut throttle = OutputThrottle::default();

        // Fragment 1 arrives (e.g. Git's 1-byte leading write `b"C"`): defer by 1ms.
        throttle.on_output(t0);

        assert!(!throttle.is_due(t0));
        assert_eq!(throttle.deadline(t0), t0 + OUTPUT_COALESCE_WINDOW);

        // Fragment 2 arrives 50us later: trailing 1ms window slides to t0 + 1.05ms.
        let t1 = t0 + Duration::from_micros(50);

        throttle.on_output(t1);

        assert!(!throttle.is_due(t1));
        assert_eq!(throttle.deadline(t1), t1 + OUTPUT_COALESCE_WINDOW);
        assert!(throttle.is_due(t1 + OUTPUT_COALESCE_WINDOW));

        // After publishing, a long idle gap followed by fragmented writes still coalesces by 1ms.
        let published_at = t1 + OUTPUT_COALESCE_WINDOW;

        throttle.on_published(published_at);

        let after_idle = published_at + Duration::from_millis(50);

        throttle.on_output(after_idle);

        assert!(!throttle.is_due(after_idle));
        assert_eq!(
            throttle.deadline(after_idle),
            after_idle + OUTPUT_COALESCE_WINDOW
        );

        throttle.on_published(after_idle + OUTPUT_COALESCE_WINDOW);

        // Continuous high-rate streaming cannot starve past the 8ms frame interval cap.
        let stream_start = after_idle + Duration::from_millis(2);

        throttle.on_output(stream_start);

        let hard_cap = (after_idle + OUTPUT_COALESCE_WINDOW + SNAPSHOT_MIN_INTERVAL)
            .max(stream_start + SNAPSHOT_MIN_INTERVAL);

        for step in 1..=20 {
            let tick = stream_start + Duration::from_micros(step * 500);

            throttle.on_output(tick);

            assert!(throttle.deadline(tick) <= hard_cap);
        }

        assert!(throttle.is_due(hard_cap));
    }

    #[test]
    fn cursor_guard_hides_during_output_restores_after_50ms_and_preserves_typing_and_alt_screen() {
        let t0 = Instant::now();

        let mut guard = OutputCursorGuard::default();

        // Command submission clears typing grace; output hides cursor for 50ms.
        assert!(!guard.on_input(b"\r", t0));

        let t_out = t0 + Duration::from_millis(2);

        guard.on_output(32, false, false, t_out);

        assert!(guard.should_hide(t_out + Duration::from_millis(1), false));

        guard.record_frame(true);

        assert_eq!(
            guard.restore_deadline(true),
            Some(t_out + CURSOR_OUTPUT_QUIET_DELAY)
        );
        assert_eq!(guard.restore_deadline(false), None);

        // Not yet elapsed at 49ms.
        assert!(!guard.on_tick(t_out + Duration::from_millis(49)));

        // At 50ms quiet, triggers restore frame once.
        let t_quiet = t_out + CURSOR_OUTPUT_QUIET_DELAY;

        assert!(guard.on_tick(t_quiet));
        assert!(!guard.should_hide(t_quiet, false));

        guard.record_frame(false);

        assert_eq!(guard.restore_deadline(true), None);

        // Interactive typing echo within grace window does not hide cursor.
        let t_type = t_quiet + Duration::from_millis(10);

        assert!(!guard.on_input(b"g", t_type));

        guard.on_output(1, false, false, t_type + Duration::from_millis(5));

        assert!(!guard.should_hide(t_type + Duration::from_millis(5), false));

        // Typing while cursor is currently hidden requests an immediate restore.
        let t_cmd = t_type + Duration::from_millis(300);

        assert!(!guard.on_input(b"\r", t_cmd));

        guard.on_output(64, false, false, t_cmd + Duration::from_millis(2));
        guard.record_frame(true);

        assert!(guard.on_input(b"x", t_cmd + Duration::from_millis(10)));
        assert!(!guard.should_hide(t_cmd + Duration::from_millis(10), false));

        // OSC 133 semantic idle and alt screen both immediately lift suppression.
        let t_osc = t_cmd + Duration::from_millis(300);

        guard.on_output(64, false, false, t_osc);

        assert!(guard.should_hide(t_osc + Duration::from_millis(1), false));

        guard.on_output(12, true, false, t_osc + Duration::from_millis(5));

        assert!(!guard.should_hide(t_osc + Duration::from_millis(5), false));

        guard.on_output(64, false, false, t_osc + Duration::from_millis(10));

        assert!(!guard.should_hide(t_osc + Duration::from_millis(11), true));
    }
}
