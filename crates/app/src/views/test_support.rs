use std::collections::HashSet;
use std::future::ready;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, LazyLock};
use std::thread::sleep as thread_sleep;
use std::time::{Duration, Instant};

use gpui::{
    App, AppContext, Bounds, Context, Entity, Modifiers, MouseButton, OperatingSystem, Pixels,
    Point, Render, TestAppContext, VisualTestContext, Window, WindowAppearance,
};
use gpui_tokio::{Tokio, init as init_tokio};
use image::{ImageBuffer, ImageFormat, Rgba};
use nmd_base::id::{ChatId, ExternalChatId, ProviderId, TerminalId, WorkspaceId};
use nmd_chat::external_sessions::ExternalScanRootsOverride;
use nmd_chat::runtime::AgentClientFactory;
use nmd_chat_ui::{ChatView, ImageLightboxView, PreparedRow};
use nmd_i18n::{ResolvedLocale, UiLocale};
use nmd_protocol::chat::{ChatBackendMeta, ChatPatch, ChatPhase, ViewOp};
use nmd_protocol::provider::ProviderType;
use nmd_protocol::workspace::{ChatLifecycle, ChatType, WorkspaceType};
use nmd_storage::error::StorageError;
use nmd_storage::records::{ChatRecord, WorkspaceConfig};
use nmd_storage::{Database, DbWrite};
use nmd_terminal::{MockPty, MockPtyController, PtySize, SessionConfig, TerminalSession};
use nmd_terminal_ui::{TerminalPane, create_wake_hook};
use nmd_ui::init as init_ui;
use parking_lot::Mutex;
use tempfile::TempDir;
use tokio::time::sleep;

use super::composer_view::ComposerView;
use super::onboarding_dialog::OnboardingDialog;
use super::quick_search_dialog::QuickSearchDialog;
use super::right_sidebar::RightSidebarPane;
use super::settings_dialog::{SettingsDialog, SettingsSection};
use super::sidebar_view::SidebarView;
use super::topbar_view::TopbarView;
use super::workspace_history_dialog::WorkspaceHistoryDialog;
use super::{MainView, ShellOverlayState, WorkspaceView};
use crate::app_runtime::{AppRuntime, HydratedShellState};
use crate::app_state::{ActiveSurface, AppState, ChatSummary, SideChatEntry, sync_ui_labels};
use crate::update::{AppUpdateStatus, UpdaterController, UpdaterRuntimeConfig};

type UpdaterConfigFactory = Box<dyn FnOnce(&Path) -> UpdaterRuntimeConfig>;

type DbSeeder = Box<dyn FnOnce(&mut DbWrite<'_>, &Path) -> Result<(), StorageError> + Send>;

static INTERNED_SELECTORS: LazyLock<Mutex<HashSet<&'static str>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

/// Interns a dynamic debug selector string once per unique value so tests avoid raw `Box::leak`.
pub(super) fn selector_str(selector: &str) -> &'static str {
    let mut set = INTERNED_SELECTORS.lock();

    if let Some(&existing) = set.get(selector) {
        return existing;
    }

    let leaked: &'static str = Box::leak(selector.to_string().into_boxed_str());
    set.insert(leaked);

    leaked
}

/// Looks up debug bounds for any static or dynamically formatted selector string.
pub(super) fn debug_bounds_of(
    visual_cx: &mut VisualTestContext,
    selector: &str,
) -> Option<Bounds<Pixels>> {
    visual_cx.debug_bounds(selector_str(selector))
}

/// Encodes a solid-color raster image in memory for attachment, clipboard, and gallery tests.
pub(super) fn make_solid_image(
    width: u32,
    height: u32,
    rgba: [u8; 4],
    format: ImageFormat,
) -> Vec<u8> {
    let img = ImageBuffer::from_pixel(width, height, Rgba(rgba));
    let mut bytes = Vec::new();
    img.write_to(&mut Cursor::new(&mut bytes), format)
        .expect("encode image");

    bytes
}

/// Encodes a solid-color PNG image in memory for image attachment and gallery tests.
pub(super) fn make_solid_png(width: u32, height: u32, rgba: [u8; 4]) -> Vec<u8> {
    make_solid_image(width, height, rgba, ImageFormat::Png)
}

/// Builds a standard test [`WorkspaceConfig`] with minimal boilerplate.
#[allow(dead_code)]
pub(super) fn test_workspace_config(
    id: &str,
    name: &str,
    root_path: impl Into<String>,
    now: u64,
) -> WorkspaceConfig {
    WorkspaceConfig {
        id: WorkspaceId::from(id),
        name: name.to_string(),
        root_path: root_path.into(),
        additional_dirs: Vec::new(),
        trust_policy: None,
        default_provider_id: None,
        workspace_type: WorkspaceType::Standard,
        bot_id: None,
        temporary: false,
        pinned: false,
        created_at_ms: now,
        updated_at_ms: now,
    }
}

/// Builds an open main [`ChatRecord`] with sensible test defaults.
#[allow(dead_code)]
pub(super) fn test_chat_record(
    chat_id: &str,
    workspace_id: &WorkspaceId,
    provider_type: ProviderType,
    cwd: impl Into<String>,
    title: &str,
    now: u64,
) -> ChatRecord {
    ChatRecord {
        chat_id: ChatId::from(chat_id),
        workspace_id: workspace_id.clone(),
        provider_id: None,
        provider_type,
        external_chat_id: ExternalChatId::from(format!("ext-{chat_id}")),
        cwd: cwd.into(),
        title: title.to_string(),
        custom_title: None,
        lifecycle: ChatLifecycle::Open,
        hibernated: false,
        pinned: false,
        chat_type: ChatType::Main,
        parent_chat_id: None,
        forked_from_turn: None,
        forked_from_item_id: None,
        pending_handoff_text: None,
        tab_order: 0,
        last_mode_id: None,
        last_model_id: None,
        last_thought_level: None,
        usage: None,
        plan: Vec::new(),
        backend_meta: ChatBackendMeta::default(),
        created_at_ms: now,
        updated_at_ms: now,
        last_activity_at_ms: None,
        archived_at_ms: None,
    }
}

/// Builder for [`AppTestHarness`] that centralizes TempDir, `AppRuntime`, `init_test_app`, and
/// `MainView` mounting so GPUI integration tests avoid repeated setup code.
#[allow(dead_code)]
pub(super) struct AppTestBuilder {
    use_disk_db: bool,
    park_on_mount: bool,
    existing_temp_dir: Option<TempDir>,
    skip_app_init: bool,
    client_factory: Option<Arc<dyn AgentClientFactory>>,
    updater_config: Option<UpdaterConfigFactory>,
    seed_db: Option<DbSeeder>,
    external_scan_roots: Option<ExternalScanRootsOverride>,
}

#[allow(dead_code)]
impl AppTestBuilder {
    pub(super) fn disk_db(mut self) -> Self {
        self.use_disk_db = true;
        self
    }

    /// Reopens an existing on-disk `TempDir` after a prior harness shutdown without re-running
    /// `init_test_app`.
    pub(super) fn reopen_dir(mut self, temp_dir: TempDir) -> Self {
        self.use_disk_db = true;
        self.existing_temp_dir = Some(temp_dir);
        self.skip_app_init = true;
        self
    }

    pub(super) fn without_app_init(mut self) -> Self {
        self.skip_app_init = true;
        self
    }

    pub(super) fn raw(mut self) -> Self {
        self.park_on_mount = false;
        self
    }

    pub(super) fn with_factory(mut self, factory: Arc<dyn AgentClientFactory>) -> Self {
        self.client_factory = Some(factory);
        self
    }

    pub(super) fn with_updater_config(
        mut self,
        build: impl FnOnce(&Path) -> UpdaterRuntimeConfig + 'static,
    ) -> Self {
        self.updater_config = Some(Box::new(build));
        self
    }

    pub(super) fn seed_db(
        mut self,
        seed: impl FnOnce(&mut DbWrite<'_>, &Path) -> Result<(), StorageError> + Send + 'static,
    ) -> Self {
        self.seed_db = Some(Box::new(seed));
        self
    }

    pub(super) fn with_external_scan_roots(
        mut self,
        claude: Option<PathBuf>,
        codex: Option<PathBuf>,
    ) -> Self {
        self.external_scan_roots = Some(
            ExternalScanRootsOverride::default()
                .with_roots(ProviderType::Claude, claude.into_iter().collect())
                .with_roots(ProviderType::Codex, codex.into_iter().collect())
                .with_roots(ProviderType::Antigravity, Vec::new()),
        );

        self
    }

    fn mount_runtime<'a>(
        temp_dir: TempDir,
        runtime: AppRuntime,
        park_on_mount: bool,
        updater_config: Option<UpdaterConfigFactory>,
        external_scan_roots: Option<ExternalScanRootsOverride>,
        cx: &'a mut TestAppContext,
    ) -> AppTestHarness<'a> {
        if let Some(roots) = external_scan_roots {
            runtime.set_external_scan_roots_override(Some(roots));
        }

        let (view, visual_cx) = if let Some(make_cfg) = updater_config {
            let cfg = make_cfg(temp_dir.path());

            cx.add_window_view(|window, cx| {
                MainView::new_with_bridge_and_updater_config(
                    Instant::now(),
                    runtime.clone(),
                    cfg,
                    window,
                    cx,
                )
            })
        } else {
            cx.add_window_view(|window, cx| {
                MainView::new_with_bridge(Instant::now(), runtime.clone(), window, cx)
            })
        };

        if park_on_mount {
            visual_cx.run_until_parked();
        }

        AppTestHarness {
            temp_dir,
            runtime,
            view,
            visual_cx,
        }
    }

    pub(super) fn mount<'a>(self, cx: &'a mut TestAppContext) -> AppTestHarness<'a> {
        let temp_dir = self
            .existing_temp_dir
            .unwrap_or_else(|| TempDir::new().expect("temp data dir"));
        let use_disk = self.use_disk_db || self.seed_db.is_some();

        if let Some(seed) = self.seed_db {
            let root = temp_dir.path().to_path_buf();
            let (db, ()) =
                Database::open_and_hydrate(root.join("nmd.sqlite"), move |db| seed(db, &root))
                    .expect("seed sqlite");
            drop(db);
        }

        let runtime = if use_disk {
            AppRuntime::open_at_with_factory(temp_dir.path().to_path_buf(), self.client_factory)
                .expect("open disk runtime")
        } else {
            AppRuntime::open_in_memory_with_factory(temp_dir.path(), self.client_factory)
                .expect("open in-memory runtime")
        };

        if !self.skip_app_init {
            init_test_app(cx);
        }

        Self::mount_runtime(
            temp_dir,
            runtime,
            self.park_on_mount,
            self.updater_config,
            self.external_scan_roots,
            cx,
        )
    }

    pub(super) async fn mount_ready<'a>(self, cx: &'a mut TestAppContext) -> AppTestHarness<'a> {
        let mut h = if !self.use_disk_db
            && let Some(seed) = self.seed_db
        {
            init_test_app(cx);
            let temp_dir = TempDir::new().expect("temp data dir");
            let runtime =
                AppRuntime::open_in_memory_with_factory(temp_dir.path(), self.client_factory)
                    .expect("open in-memory runtime");
            let root = temp_dir.path().to_path_buf();

            runtime
                .db()
                .write(move |db| seed(db, &root))
                .await
                .expect("seed in-memory sqlite");

            runtime
                .refresh_initial_hydration_for_test()
                .await
                .expect("refresh hydration");

            Self::mount_runtime(
                temp_dir,
                runtime,
                self.park_on_mount,
                self.updater_config,
                self.external_scan_roots,
                cx,
            )
        } else {
            self.mount(cx)
        };

        h.wait_ready().await;

        h
    }
}

/// Self-contained GPUI desktop test harness keeping the temporary data directory alive and
/// exposing semantic interaction and wait helpers.
#[allow(dead_code)]
pub(super) struct AppTestHarness<'a> {
    pub(super) temp_dir: TempDir,
    pub(super) runtime: AppRuntime,
    pub(super) view: Entity<MainView>,
    pub(super) visual_cx: &'a mut VisualTestContext,
}

#[allow(dead_code)]
impl<'a> AppTestHarness<'a> {
    pub(super) fn builder() -> AppTestBuilder {
        AppTestBuilder {
            use_disk_db: false,
            park_on_mount: true,
            existing_temp_dir: None,
            skip_app_init: false,
            client_factory: None,
            updater_config: None,
            seed_db: None,
            external_scan_roots: None,
        }
    }

    pub(super) fn new(cx: &'a mut TestAppContext) -> Self {
        Self::builder().mount(cx)
    }

    pub(super) fn disk(cx: &'a mut TestAppContext) -> Self {
        Self::builder().disk_db().mount(cx)
    }

    pub(super) fn with_factory(
        factory: Arc<dyn AgentClientFactory>,
        cx: &'a mut TestAppContext,
    ) -> Self {
        Self::builder().raw().with_factory(factory).mount(cx)
    }

    pub(super) fn store(&mut self) -> Entity<AppState> {
        self.view
            .read_with(self.visual_cx, |view, _| view.store.clone())
    }

    pub(super) fn read_store<R>(&mut self, f: impl FnOnce(&AppState, &App) -> R) -> R {
        let store = self.store();
        store.read_with(self.visual_cx, f)
    }

    pub(super) fn update_store<R>(
        &mut self,
        f: impl FnOnce(&mut AppState, &mut Context<AppState>) -> R,
    ) -> R {
        let store = self.store();
        store.update(self.visual_cx, f)
    }

    pub(super) fn overlays(&mut self) -> Entity<ShellOverlayState> {
        self.view
            .read_with(self.visual_cx, |view, _| view.overlays.clone())
    }

    pub(super) fn sidebar(&mut self) -> Entity<SidebarView> {
        self.view
            .read_with(self.visual_cx, |view, _| view.sidebar().clone())
    }

    pub(super) fn topbar(&mut self) -> Entity<TopbarView> {
        self.view
            .read_with(self.visual_cx, |view, _| view.topbar().clone())
    }

    pub(super) fn updater(&mut self) -> Entity<UpdaterController> {
        self.view
            .read_with(self.visual_cx, |view, _| view.updater().clone())
    }

    pub(super) fn right_sidebar(&mut self) -> Entity<RightSidebarPane> {
        self.view.read_with(self.visual_cx, |view, cx| {
            view.workspace_view().read(cx).right_sidebar().clone()
        })
    }

    pub(super) fn composer(&mut self) -> Entity<ComposerView> {
        self.view.read_with(self.visual_cx, |view, cx| {
            view.workspace_view().read(cx).composer_view().clone()
        })
    }

    pub(super) fn active_chat_view(&mut self) -> Entity<ChatView> {
        self.view.read_with(self.visual_cx, |view, cx| {
            view.workspace_view()
                .read(cx)
                .active_chat_pane()
                .expect("active chat view")
        })
    }

    pub(super) fn open_settings_section(
        &mut self,
        section: SettingsSection,
    ) -> Entity<SettingsDialog> {
        let (overlays, dialog) = self.view.update(self.visual_cx, |v, cx| {
            (v.overlays().clone(), v.settings_dialog(cx))
        });
        overlays.update(self.visual_cx, |o, cx| o.open_settings(cx));

        if section != SettingsSection::General {
            dialog.update(self.visual_cx, |d, cx| d.set_section_for_test(section, cx));
        }

        self.visual_cx.run_until_parked();

        dialog
    }

    pub(super) fn add_workspace(&mut self, path: &Path, name: Option<&str>) -> WorkspaceConfig {
        let store = self.store();

        store.update(self.visual_cx, |store, cx| {
            store
                .add_workspace(
                    path.to_string_lossy().to_string(),
                    name.map(str::to_string),
                    cx,
                )
                .expect("add workspace")
        })
    }

    pub(super) fn create_chat(
        &mut self,
        ws_id: &WorkspaceId,
        provider_id: Option<ProviderId>,
        title: Option<&str>,
    ) -> ChatSummary {
        let store = self.store();

        let chat = store.update(self.visual_cx, |store, cx| {
            store
                .create_chat(
                    Some(ws_id.clone()),
                    provider_id,
                    title.map(str::to_string),
                    cx,
                )
                .expect("create chat")
        });

        self.visual_cx.run_until_parked();

        chat
    }

    pub(super) fn create_workspace_and_chat(
        &mut self,
        path: &Path,
        ws_name: Option<&str>,
        provider_id: Option<ProviderId>,
        chat_title: Option<&str>,
    ) -> (WorkspaceConfig, ChatSummary) {
        let ws = self.add_workspace(path, ws_name);
        let chat = self.create_chat(&ws.id, provider_id, chat_title);

        (ws, chat)
    }

    pub(super) async fn create_side_chat(
        &mut self,
        parent: &ChatId,
        title: Option<&str>,
    ) -> SideChatEntry {
        let store = self.store();

        let chat = store
            .update(self.visual_cx, |s, cx| {
                s.create_side_chat(parent, title.map(str::to_string), cx)
            })
            .await
            .expect("create side chat");

        self.visual_cx.run_until_parked();

        chat
    }

    pub(super) fn open_chat_drawer_with_mock_pty(
        &mut self,
        chat_id: &ChatId,
    ) -> (
        TerminalId,
        Entity<TerminalPane>,
        MockPtyController,
        TerminalSession,
    ) {
        let store = self.store();

        let drawer_id = store
            .update(self.visual_cx, |store, cx| {
                store.open_or_create_chat_drawer(chat_id, cx)
            })
            .expect("open chat drawer")
            .id;
        let (pane, controller, session) = self.attach_mock_terminal(drawer_id.clone());

        (drawer_id, pane, controller, session)
    }

    pub(super) fn attach_mock_terminal(
        &mut self,
        terminal_id: TerminalId,
    ) -> (Entity<TerminalPane>, MockPtyController, TerminalSession) {
        let (pty, controller) = MockPty::pair();
        let (wake_hook, wake_signal, wake_rx) = create_wake_hook();

        let session_cfg = SessionConfig {
            size: PtySize {
                cols: 80,
                rows: 24,
                cell_width: 8,
                cell_height: 16,
            },
            command_blocks: true,
            shell_integration: false,
            wake: Some(wake_hook),
            ..SessionConfig::default()
        };

        let (pane, session) = self.view.update(self.visual_cx, |main_view, cx| {
            let handle = Tokio::handle(cx);

            let _registry = main_view
                .state()
                .read(cx)
                .runtime()
                .ensure_terminal_registry(cx);

            let (session, events) = TerminalSession::from_pty(&handle, pty, session_cfg)
                .expect("mock terminal session");

            let pane = main_view.workspace_view().update(cx, |workspace_view, cx| {
                workspace_view
                    .attach_test_terminal_session(
                        terminal_id,
                        session.clone(),
                        events,
                        Some((wake_signal, wake_rx)),
                        cx,
                    )
                    .expect("attach mock terminal")
            });

            (pane, session)
        });

        self.visual_cx.run_until_parked();

        (pane, controller, session)
    }

    pub(super) fn wait_sync(
        &mut self,
        timeout: Duration,
        mut predicate: impl FnMut(&mut VisualTestContext) -> bool,
    ) -> bool {
        let deadline = Instant::now() + timeout;

        while Instant::now() < deadline {
            self.visual_cx.run_until_parked();
            if predicate(self.visual_cx) {
                return true;
            }
            thread_sleep(Duration::from_millis(10));
        }

        self.visual_cx.run_until_parked();

        predicate(self.visual_cx)
    }

    pub(super) fn wait_for_terminal_text(&mut self, session: &TerminalSession, needle: &str) {
        assert!(
            self.wait_sync(Duration::from_secs(3), |_| {
                session.latest_frame().plain_text().contains(needle)
            }),
            "timed out waiting for terminal text containing {needle:?}; got: {:?}",
            session.latest_frame().plain_text()
        );
    }

    /// Flushes pending composer drafts and shuts down the runtime, returning `TempDir` for a
    /// clean disk restart via `AppTestHarness::builder().reopen_dir(dir)`.
    pub(super) async fn shutdown_for_restart(self) -> TempDir {
        self.view.update(self.visual_cx, |main_view, cx| {
            main_view.flush_pending_drafts(cx);
        });
        self.runtime.shutdown().await;
        self.temp_dir
    }

    pub(super) fn rehydrate_from_disk(&self) -> HydratedShellState {
        AppRuntime::open_at(self.temp_dir.path().to_path_buf())
            .expect("reopen bridge")
            .hydrate_initial_state()
            .expect("rehydrate")
    }

    pub(super) fn select_chat(&mut self, chat_id: &ChatId) {
        let store = self.store();
        store.update(self.visual_cx, |store, cx| store.select_chat(chat_id, cx));
        self.visual_cx.run_until_parked();
    }

    pub(super) fn active_chat_id(&mut self) -> Option<ChatId> {
        let store = self.store();
        store.read_with(self.visual_cx, |s, _| s.active_chat_id().cloned())
    }

    pub(super) fn set_draft(&mut self, text: &str) {
        let composer = self.composer();
        composer.update_in(self.visual_cx, |composer, window, cx| {
            composer.set_draft_text(text, window, cx);
        });
        self.visual_cx.run_until_parked();
    }

    pub(super) fn draft_text(&mut self) -> String {
        let composer = self.composer();
        composer.read_with(self.visual_cx, |c, cx| c.draft_text(cx))
    }

    pub(super) fn submit_prompt(&mut self, text: &str) {
        let composer = self.composer();
        composer.update_in(self.visual_cx, |composer, window, cx| {
            composer.set_draft_text(text, window, cx);
            composer.submit_current(window, cx);
        });
    }

    pub(super) async fn wait_ready(&mut self) {
        wait_for_runtime(&self.runtime, self.visual_cx).await;
    }

    pub(super) fn park(&mut self) {
        self.visual_cx.run_until_parked();
    }

    pub(super) fn bounds(&mut self, selector: &str) -> Option<Bounds<Pixels>> {
        debug_bounds_of(self.visual_cx, selector)
    }

    pub(super) fn click(&mut self, selector: &str) {
        click_debug(self.visual_cx, selector);
    }

    pub(super) fn click_no_park(&mut self, selector: &str) {
        click_debug_no_park(self.visual_cx, selector);
    }

    pub(super) fn right_click(&mut self, selector: &str) {
        let bounds = debug_bounds_of(self.visual_cx, selector)
            .unwrap_or_else(|| panic!("expected debug selector `{selector}` to be rendered"));
        let center = bounds.center();
        self.visual_cx
            .simulate_mouse_down(center, MouseButton::Right, Modifiers::none());
        self.visual_cx
            .simulate_mouse_up(center, MouseButton::Right, Modifiers::none());
        self.visual_cx.run_until_parked();
    }

    pub(super) fn click_point(&mut self, pos: Point<Pixels>) {
        self.visual_cx.simulate_click(pos, Modifiers::none());
        self.visual_cx.run_until_parked();
    }

    pub(super) fn move_mouse(&mut self, pos: Point<Pixels>) {
        self.visual_cx
            .simulate_mouse_move(pos, None, Modifiers::none());
        self.visual_cx.run_until_parked();
    }

    pub(super) fn keystrokes(&mut self, keys: &str) {
        self.visual_cx.simulate_keystrokes(keys);
        self.visual_cx.run_until_parked();
    }

    pub(super) fn mod_prefix(&mut self) -> &'static str {
        self.visual_cx.update(|_window, cx| {
            if cx.platform_info().os == OperatingSystem::Mac {
                "cmd"
            } else {
                "ctrl"
            }
        })
    }

    pub(super) fn drag(&mut self, start: Point<Pixels>, end: Point<Pixels>) {
        self.visual_cx
            .simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
        self.visual_cx
            .simulate_mouse_move(end, Some(MouseButton::Left), Modifiers::none());
        self.visual_cx
            .simulate_mouse_up(end, MouseButton::Left, Modifiers::none());
        self.visual_cx.run_until_parked();
    }

    pub(super) fn step_frame(&mut self, advance_ms: u64) -> usize {
        if advance_ms > 0 {
            self.visual_cx
                .background_executor
                .advance_clock(Duration::from_millis(advance_ms));
        }

        let frames = self
            .visual_cx
            .update(|window, cx| window.simulate_next_frame(cx));
        self.visual_cx.run_until_parked();

        frames
    }

    pub(super) fn advance_frames(&mut self, count: usize, step_ms: u64) {
        advance_frames(self.visual_cx, count, step_ms);
    }

    pub(super) fn drain_animations(&mut self, max_frames: usize, step_ms: u64) -> usize {
        drain_animation_frames(self.visual_cx, max_frames, step_ms)
    }

    pub(super) async fn wait_visible(&mut self, selector: &str) {
        assert!(
            pump_until(self.visual_cx, |vcx| debug_bounds_of(vcx, selector)
                .is_some())
            .await,
            "expected debug selector `{selector}` to become visible"
        );
    }

    pub(super) async fn wait_hidden(&mut self, selector: &str) {
        assert!(
            pump_until(self.visual_cx, |vcx| debug_bounds_of(vcx, selector)
                .is_none())
            .await,
            "expected debug selector `{selector}` to become hidden"
        );
    }

    pub(super) async fn wait_phase(&mut self, chat_id: &ChatId, expected: ChatPhase) {
        let store = self.store();

        assert!(
            pump_until(self.visual_cx, |vcx| {
                store.read_with(vcx, |s, _| {
                    s.chats()
                        .iter()
                        .find(|c| &c.chat_id == chat_id)
                        .is_some_and(|c| c.phase == expected)
                })
            })
            .await,
            "expected chat `{}` to reach phase {expected:?}",
            chat_id.as_str()
        );
    }

    pub(super) async fn wait_active_phase(&mut self, expected: ChatPhase) {
        let chat = self.active_chat_view();

        assert!(
            pump_until(self.visual_cx, |vcx| {
                chat.read_with(vcx, |pane, _| pane.slots().phase == expected)
            })
            .await,
            "expected active chat view to reach phase {expected:?}"
        );
    }

    pub(super) async fn wait_rows(
        &mut self,
        mut predicate: impl FnMut(&[Rc<PreparedRow>]) -> bool,
    ) {
        let chat = self.active_chat_view();

        assert!(
            pump_until(self.visual_cx, |vcx| {
                chat.read_with(vcx, |pane, _| predicate(pane.rows()))
            })
            .await,
            "timed out waiting for ChatView rows predicate"
        );
    }

    pub(super) async fn wait_turn_footers(&mut self, expected_min: usize) {
        self.wait_rows(|rows| {
            rows.iter()
                .filter(|row| matches!(row.as_ref(), PreparedRow::TurnFooter(_)))
                .count()
                >= expected_min
        })
        .await;
    }

    pub(super) async fn wait_updater_status(&mut self, expected: AppUpdateStatus) {
        let updater = self.updater();

        assert!(
            pump_until(self.visual_cx, |vcx| {
                updater.read_with(vcx, |c, _| c.state().status) == expected
            })
            .await,
            "expected updater status to reach {expected:?}"
        );
    }

    pub(super) fn apply_chat_patch(
        &mut self,
        chat_id: &ChatId,
        from_revision: u64,
        to_revision: u64,
        ops: Vec<ViewOp>,
    ) {
        let chat = self.active_chat_view();

        chat.update(self.visual_cx, |pane, cx| {
            pane.apply_patches_batch(
                &[ChatPatch {
                    chat_id: chat_id.clone(),
                    from_revision,
                    to_revision,
                    ops,
                }],
                cx,
            );
        });

        self.park();
    }
}

/// Lightweight test harness for mounting a single panel view directly with hydrated `AppState`
/// and `ShellOverlayState` without constructing the full `MainView` shell.
#[allow(dead_code)]
pub(super) struct PanelTestHarness<'a, V: 'static> {
    pub(super) temp_dir: TempDir,
    pub(super) runtime: AppRuntime,
    pub(super) store: Entity<AppState>,
    pub(super) overlays: Entity<ShellOverlayState>,
    pub(super) panel: Entity<V>,
    pub(super) visual_cx: &'a mut VisualTestContext,
}

#[allow(dead_code)]
impl<'a, V: Render + 'static> PanelTestHarness<'a, V> {
    pub(super) fn mount(
        cx: &'a mut TestAppContext,
        build: impl FnOnce(
            Entity<AppState>,
            Entity<ShellOverlayState>,
            &mut Window,
            &mut Context<V>,
        ) -> V,
    ) -> Self {
        Self::mount_with_setup(cx, |_, _| {}, build)
    }

    pub(super) fn mount_with_setup(
        cx: &'a mut TestAppContext,
        setup_store: impl FnOnce(&Entity<AppState>, &mut App),
        build: impl FnOnce(
            Entity<AppState>,
            Entity<ShellOverlayState>,
            &mut Window,
            &mut Context<V>,
        ) -> V,
    ) -> Self {
        let temp_dir = TempDir::new().expect("temp data dir");
        let runtime = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory runtime");
        let hydrated = runtime.hydrate_initial_state().expect("hydrate state");
        init_test_app(cx);

        let (store, overlays) = cx.update(|cx| {
            let store = cx.new(|cx| {
                AppState::hydrate(runtime.clone(), hydrated, WindowAppearance::Light, cx)
            });
            setup_store(&store, cx);
            let overlays = cx.new(ShellOverlayState::new);
            (store, overlays)
        });

        let panel_store = store.clone();
        let panel_overlays = overlays.clone();
        let (panel, visual_cx) =
            cx.add_window_view(|window, cx| build(panel_store, panel_overlays, window, cx));
        visual_cx.run_until_parked();

        Self {
            temp_dir,
            runtime,
            store,
            overlays,
            panel,
            visual_cx,
        }
    }

    pub(super) fn bounds(&mut self, selector: &str) -> Option<Bounds<Pixels>> {
        debug_bounds_of(self.visual_cx, selector)
    }

    pub(super) fn click(&mut self, selector: &str) {
        click_debug(self.visual_cx, selector);
    }
}

pub(crate) fn init_test_app(cx: &mut TestAppContext) {
    cx.background_executor.allow_parking();

    cx.update(|cx| {
        init_tokio(cx);
        init_ui(cx, WindowAppearance::Light);
        UiLocale::set(cx, ResolvedLocale::En);
        sync_ui_labels(cx);
    });
}

fn click_debug(visual_cx: &mut VisualTestContext, selector: &str) {
    click_debug_no_park(visual_cx, selector);
    visual_cx.run_until_parked();
}

fn click_debug_no_park(visual_cx: &mut VisualTestContext, selector: &str) {
    let bounds = debug_bounds_of(visual_cx, selector)
        .unwrap_or_else(|| panic!("expected debug selector `{selector}` to be rendered"));
    visual_cx.simulate_click(bounds.center(), Modifiers::none());
}

pub(super) fn advance_frames(visual_cx: &mut VisualTestContext, count: usize, step_ms: u64) {
    for _ in 0..count {
        if step_ms > 0 {
            visual_cx
                .background_executor
                .advance_clock(Duration::from_millis(step_ms));
        }

        let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
        visual_cx.run_until_parked();
    }
}

pub(super) fn drain_animation_frames(
    visual_cx: &mut VisualTestContext,
    max_frames: usize,
    step_ms: u64,
) -> usize {
    let mut executed = 0;

    for _ in 0..max_frames {
        if step_ms > 0 {
            visual_cx
                .background_executor
                .advance_clock(Duration::from_millis(step_ms));
        }

        let ran = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
        visual_cx.run_until_parked();

        if ran == 0 {
            break;
        }

        executed += 1;
    }

    executed
}

pub(super) async fn settle_background(
    visual_cx: &mut VisualTestContext,
    iters: usize,
    step_ms: u64,
) {
    for _ in 0..iters {
        visual_cx.run_until_parked();
        visual_cx
            .background_executor
            .timer(Duration::from_millis(step_ms))
            .await;
    }
}

async fn poll_until_some<T, F, Fut>(
    visual_cx: &mut VisualTestContext,
    max_iters: usize,
    step_ms: u64,
    advance_bg_timer: bool,
    mut fetch: F,
) -> Option<T>
where
    F: FnMut(&mut VisualTestContext) -> Fut,
    Fut: Future<Output = Option<T>>,
{
    for _ in 0..max_iters {
        visual_cx.run_until_parked();

        if let Some(value) = fetch(visual_cx).await {
            return Some(value);
        }

        if advance_bg_timer {
            visual_cx
                .background_executor
                .timer(Duration::from_millis(step_ms))
                .await;
        }

        let real_ms = if advance_bg_timer {
            step_ms.clamp(2, 8)
        } else {
            step_ms
        };

        let real_yield = visual_cx.update(|_window, cx| {
            Tokio::spawn(cx, async move {
                sleep(Duration::from_millis(real_ms)).await;
            })
        });
        let _ = real_yield.await;
    }

    None
}

pub(super) async fn wait_until<F>(
    visual_cx: &mut VisualTestContext,
    max_iters: usize,
    step_ms: u64,
    mut predicate: F,
) -> bool
where
    F: FnMut(&mut VisualTestContext) -> bool,
{
    poll_until_some(visual_cx, max_iters, step_ms, true, |vcx| {
        ready(predicate(vcx).then_some(()))
    })
    .await
    .is_some()
}

pub(super) async fn wait_until_value<T, F, Fut>(
    visual_cx: &mut VisualTestContext,
    max_iters: usize,
    step_ms: u64,
    mut fetch: F,
) -> Option<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Option<T>>,
{
    poll_until_some(visual_cx, max_iters, step_ms, true, |_| fetch()).await
}

pub(super) async fn pump_until_async<F, Fut>(
    visual_cx: &mut VisualTestContext,
    max_iters: usize,
    step_ms: u64,
    mut predicate: F,
) -> bool
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    poll_until_some(visual_cx, max_iters, step_ms, true, |_| {
        let fut = predicate();
        async move { fut.await.then_some(()) }
    })
    .await
    .is_some()
}

pub(super) async fn pump_until<F>(visual_cx: &mut VisualTestContext, mut predicate: F) -> bool
where
    F: FnMut(&mut VisualTestContext) -> bool,
{
    poll_until_some(visual_cx, 120, 12, false, |vcx| {
        ready(predicate(vcx).then_some(()))
    })
    .await
    .is_some()
}

pub(super) async fn wait_for_runtime(bridge: &AppRuntime, visual_cx: &mut VisualTestContext) {
    assert!(
        wait_until(visual_cx, 80, 10, |_| bridge.chat_runtime().is_some()).await,
        "runtime bridge failed to initialize"
    );
}

impl MainView {
    pub fn state(&self) -> &Entity<AppState> {
        &self.store
    }

    pub fn active_surface(&self, cx: &App) -> ActiveSurface {
        self.store.read(cx).active_surface()
    }

    pub fn set_surface(&self, surface: ActiveSurface, cx: &mut App) {
        self.store.update(cx, |store, cx| {
            store.set_surface(surface, cx);
        });
    }

    pub fn toggle_quick_appearance(&self, cx: &mut App) {
        self.store.update(cx, |store, cx| {
            store.toggle_quick_appearance(cx);
        });
    }

    pub fn toggle_locale(&self, cx: &mut App) {
        self.store.update(cx, |store, cx| {
            store.toggle_locale(cx);
        });
    }

    pub(crate) fn topbar(&self) -> &Entity<TopbarView> {
        &self.topbar
    }

    pub(crate) fn topbar_render_count(&self, cx: &App) -> usize {
        self.topbar.read(cx).render_count()
    }

    pub(crate) fn sidebar(&self) -> &Entity<SidebarView> {
        &self.sidebar
    }

    pub(crate) fn sidebar_render_count(&self, cx: &App) -> usize {
        self.sidebar.read(cx).render_count()
    }

    pub(crate) fn workspace_view(&self) -> &Entity<WorkspaceView> {
        &self.workspace_view
    }

    pub(crate) fn overlays(&self) -> &Entity<ShellOverlayState> {
        &self.overlays
    }

    pub(crate) fn quick_search(&self, cx: &mut App) -> Entity<QuickSearchDialog> {
        self.overlay_host
            .update(cx, |host, cx| host.ensure_quick_search(cx))
    }

    pub(crate) fn resume_session_dialog(&self, cx: &mut App) -> Entity<WorkspaceHistoryDialog> {
        self.overlay_host
            .update(cx, |host, cx| host.ensure_resume_session(cx))
    }

    pub(crate) fn project_history(&self, cx: &mut App) -> Entity<WorkspaceHistoryDialog> {
        self.overlay_host
            .update(cx, |host, cx| host.ensure_project_history(cx))
    }

    pub(crate) fn settings_dialog(&self, cx: &mut App) -> Entity<SettingsDialog> {
        self.overlay_host
            .update(cx, |host, cx| host.ensure_settings_dialog(cx))
    }

    pub(crate) fn onboarding_dialog(&self, cx: &mut App) -> Entity<OnboardingDialog> {
        self.overlay_host
            .update(cx, |host, cx| host.ensure_onboarding_dialog(cx))
    }

    pub(crate) fn image_lightbox(&self, cx: &mut App) -> Entity<ImageLightboxView> {
        self.overlay_host
            .update(cx, |host, cx| host.ensure_image_lightbox(cx))
    }

    pub(crate) fn updater(&self) -> &Entity<UpdaterController> {
        &self.updater
    }
}
