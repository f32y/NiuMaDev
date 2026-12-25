use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    AppContext, Context, Entity, Modifiers, Render, TestAppContext, VisualTestContext, Window,
    WindowAppearance,
};
use gpui_tokio::Tokio;
use nmd_chat::runtime::AgentClientFactory;
use nmd_i18n::ResolvedLocale;
use tempfile::TempDir;
use tokio::time::sleep;

use super::{MainView, ShellOverlayState};
use crate::app_runtime::AppRuntime;
use crate::app_state::{AppState, sync_ui_labels};

/// Builder for [`AppTestHarness`] that centralizes TempDir, `AppRuntime`, `init_test_app`, and
/// `MainView` mounting so GPUI integration tests avoid repeated boilerplate.
#[allow(dead_code)]
pub(super) struct AppTestBuilder {
    use_disk_db: bool,
    client_factory: Option<Arc<dyn AgentClientFactory>>,
}

#[allow(dead_code)]
impl AppTestBuilder {
    pub(super) fn disk_db(mut self) -> Self {
        self.use_disk_db = true;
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
        let (view, visual_cx) = mount_main_view(runtime.clone(), cx);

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
            client_factory: None,
        }
    }

    pub(super) fn store(&mut self) -> Entity<AppState> {
        self.view
            .read_with(self.visual_cx, |view, _| view.store.clone())
    }

    pub(super) async fn wait_ready(&mut self) {
        wait_for_runtime(&self.runtime, self.visual_cx).await;
    }

    pub(super) fn click(&mut self, selector: &'static str) {
        click_debug(self.visual_cx, selector);
    }

    pub(super) async fn wait_visible(&mut self, selector: &'static str) {
        assert!(
            pump_until(self.visual_cx, |vcx| vcx.debug_bounds(selector).is_some()).await,
            "expected debug selector `{selector}` to become visible"
        );
    }

    pub(super) async fn wait_hidden(&mut self, selector: &'static str) {
        assert!(
            pump_until(self.visual_cx, |vcx| vcx.debug_bounds(selector).is_none()).await,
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

pub(super) fn click_debug(visual_cx: &mut VisualTestContext, selector: &'static str) {
    let bounds = visual_cx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("expected debug selector `{selector}` to be rendered"));
    visual_cx.simulate_click(bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();
}

pub(super) fn click_debug_no_park(visual_cx: &mut VisualTestContext, selector: &'static str) {
    let bounds = visual_cx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("expected debug selector `{selector}` to be rendered"));
    visual_cx.simulate_click(bounds.center(), Modifiers::none());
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
