use std::collections::HashSet;
use std::io::Cursor;
use std::path::Path;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use gpui::{
    App, AppContext, Bounds, Context, Entity, Modifiers, MouseButton, Pixels, Point, Render,
    TestAppContext, VisualTestContext, Window, WindowAppearance,
};
use gpui_tokio::Tokio;
use nmd_base::id::ProviderId;
use nmd_chat::runtime::AgentClientFactory;
use nmd_chat_ui::{ChatView, ImageLightboxView};
use nmd_i18n::ResolvedLocale;
use nmd_storage::records::WorkspaceConfig;
use parking_lot::Mutex;
use tempfile::TempDir;
use tokio::time::sleep;

use super::composer_view::ComposerView;
use super::onboarding_dialog::OnboardingDialog;
use super::quick_search_dialog::QuickSearchDialog;
use super::settings_dialog::SettingsDialog;
use super::sidebar_view::SidebarView;
use super::topbar_view::TopbarView;
use super::workspace_history_dialog::WorkspaceHistoryDialog;
use super::{MainView, ShellOverlayState, WorkspaceView};
use crate::app_runtime::AppRuntime;
use crate::app_state::{ActiveSurface, AppState, ChatSummary, sync_ui_labels};
use crate::update::UpdaterController;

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

/// Encodes a solid-color PNG image in memory for image attachment and gallery tests.
pub(super) fn make_solid_png(width: u32, height: u32, rgba: [u8; 4]) -> Vec<u8> {
    let mut img_buf = image::RgbaImage::new(width, height);

    for pixel in img_buf.pixels_mut() {
        *pixel = image::Rgba(rgba);
    }

    let mut bytes = Vec::new();
    let mut cursor = Cursor::new(&mut bytes);
    image::DynamicImage::ImageRgba8(img_buf)
        .write_to(&mut cursor, image::ImageFormat::Png)
        .expect("encode png");

    bytes
}

/// Builder for [`AppTestHarness`] that centralizes TempDir, `AppRuntime`, `init_test_app`, and
/// `MainView` mounting so GPUI integration tests avoid repeated setup code.
#[allow(dead_code)]
pub(super) struct AppTestBuilder {
    use_disk_db: bool,
    park_on_mount: bool,
    client_factory: Option<Arc<dyn AgentClientFactory>>,
}

#[allow(dead_code)]
impl AppTestBuilder {
    pub(super) fn disk_db(mut self) -> Self {
        self.use_disk_db = true;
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

    pub(super) fn mount<'a>(self, cx: &'a mut TestAppContext) -> AppTestHarness<'a> {
        let temp_dir = TempDir::new().expect("temp data dir");

        let runtime = if self.use_disk_db {
            AppRuntime::open_at_with_factory(temp_dir.path().to_path_buf(), self.client_factory)
                .expect("open disk runtime")
        } else {
            AppRuntime::open_in_memory_with_factory(temp_dir.path(), self.client_factory)
                .expect("open in-memory runtime")
        };

        init_test_app(cx);

        let (view, visual_cx) = if self.park_on_mount {
            mount_main_view(runtime.clone(), cx)
        } else {
            mount_main_view_raw(runtime.clone(), cx)
        };

        AppTestHarness {
            temp_dir,
            runtime,
            view,
            visual_cx,
        }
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
            client_factory: None,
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

    pub(super) fn overlays(&mut self) -> Entity<ShellOverlayState> {
        self.view
            .read_with(self.visual_cx, |view, _| view.overlays.clone())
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
                .active_chat_view()
                .expect("active chat view")
        })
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

    pub(super) fn create_workspace_and_chat(
        &mut self,
        path: &Path,
        ws_name: Option<&str>,
        provider_id: Option<ProviderId>,
        chat_title: Option<&str>,
    ) -> (WorkspaceConfig, ChatSummary) {
        let ws = self.add_workspace(path, ws_name);
        let store = self.store();

        let chat = store.update(self.visual_cx, |store, cx| {
            store
                .create_chat(
                    Some(ws.id.clone()),
                    provider_id,
                    chat_title.map(str::to_string),
                    cx,
                )
                .expect("create chat")
        });

        self.visual_cx.run_until_parked();

        (ws, chat)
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

    pub(super) fn bounds(&mut self, selector: &str) -> Option<Bounds<Pixels>> {
        debug_bounds_of(self.visual_cx, selector)
    }

    pub(super) fn click(&mut self, selector: &str) {
        click_debug(self.visual_cx, selector);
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
        let temp_dir = TempDir::new().expect("temp data dir");
        let runtime = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory runtime");
        let hydrated = runtime.hydrate_initial_state().expect("hydrate state");
        init_test_app(cx);

        let (store, overlays) = cx.update(|cx| {
            let store = cx.new(|cx| {
                AppState::hydrate(runtime.clone(), hydrated, WindowAppearance::Light, cx)
            });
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
}

pub(super) fn init_test_app(cx: &mut TestAppContext) {
    cx.background_executor.allow_parking();

    cx.update(|cx| {
        gpui_tokio::init(cx);
        nmd_ui::init(cx, WindowAppearance::Light);
        nmd_i18n::UiLocale::init(cx, ResolvedLocale::En);
        sync_ui_labels(cx);
    });
}

pub(super) fn mount_main_view_raw(
    bridge: AppRuntime,
    cx: &mut TestAppContext,
) -> (Entity<MainView>, &mut VisualTestContext) {
    cx.add_window_view(|window, cx| MainView::new_with_bridge(Instant::now(), bridge, window, cx))
}

pub(super) fn mount_main_view(
    bridge: AppRuntime,
    cx: &mut TestAppContext,
) -> (Entity<MainView>, &mut VisualTestContext) {
    let (view, visual_cx) = mount_main_view_raw(bridge, cx);
    visual_cx.run_until_parked();
    (view, visual_cx)
}

pub(super) fn click_debug(visual_cx: &mut VisualTestContext, selector: &str) {
    let bounds = debug_bounds_of(visual_cx, selector)
        .unwrap_or_else(|| panic!("expected debug selector `{selector}` to be rendered"));
    visual_cx.simulate_click(bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();
}

pub(super) fn click_debug_no_park(visual_cx: &mut VisualTestContext, selector: &str) {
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

pub(super) async fn wait_until<F>(
    visual_cx: &mut VisualTestContext,
    max_iters: usize,
    step_ms: u64,
    mut predicate: F,
) -> bool
where
    F: FnMut(&mut VisualTestContext) -> bool,
{
    for _ in 0..max_iters {
        visual_cx.run_until_parked();

        if predicate(visual_cx) {
            return true;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(step_ms))
            .await;

        let real_yield = visual_cx.update(|_window, cx| {
            let real_ms = step_ms.clamp(2, 8);
            Tokio::spawn(cx, async move {
                sleep(Duration::from_millis(real_ms)).await;
            })
        });
        let _ = real_yield.await;
    }

    false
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
    for _ in 0..max_iters {
        visual_cx.run_until_parked();

        if let Some(value) = fetch().await {
            return Some(value);
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(step_ms))
            .await;

        let real_yield = visual_cx.update(|_window, cx| {
            let real_ms = step_ms.clamp(2, 8);
            Tokio::spawn(cx, async move {
                sleep(Duration::from_millis(real_ms)).await;
            })
        });
        let _ = real_yield.await;
    }

    None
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
    wait_until_value(visual_cx, max_iters, step_ms, || {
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
    for _ in 0..120 {
        visual_cx.run_until_parked();

        if predicate(visual_cx) {
            return true;
        }

        let wait = visual_cx.update(|_window, cx| {
            Tokio::spawn(cx, async {
                sleep(Duration::from_millis(12)).await;
            })
        });
        let _ = wait.await;
    }

    false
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
