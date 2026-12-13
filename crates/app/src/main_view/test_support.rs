use std::time::{Duration, Instant};

use gpui::{
    Bounds, Entity, Modifiers, Pixels, TestAppContext, VisualTestContext, WindowAppearance,
};
use gpui_tokio::Tokio;
use nmd_protocol::state::ResolvedLocale;
use tempfile::TempDir;
use tokio::time::sleep;

use super::MainView;
use crate::app_store::sync_ui_labels;
use crate::runtime_bridge::RuntimeBridge;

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
    bridge: RuntimeBridge,
    cx: &mut TestAppContext,
) -> (Entity<MainView>, &mut VisualTestContext) {
    cx.add_window_view(|window, cx| MainView::new_with_bridge(Instant::now(), bridge, window, cx))
}

pub(super) fn mount_main_view(
    bridge: RuntimeBridge,
    cx: &mut TestAppContext,
) -> (Entity<MainView>, &mut VisualTestContext) {
    let (view, visual_cx) = mount_main_view_raw(bridge, cx);

    visual_cx.run_until_parked();

    (view, visual_cx)
}

#[allow(dead_code)]
pub(super) fn boot_main_view(
    cx: &mut TestAppContext,
) -> (
    TempDir,
    RuntimeBridge,
    Entity<MainView>,
    &mut VisualTestContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = RuntimeBridge::open_at(temp_dir.path().to_path_buf()).expect("open bridge");

    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);

    (temp_dir, bridge, view, visual_cx)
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

#[allow(dead_code)]
pub(super) fn click_center(visual_cx: &mut VisualTestContext, bounds: Bounds<Pixels>) {
    visual_cx.simulate_click(bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();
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

pub(super) async fn wait_for_runtime(bridge: &RuntimeBridge, visual_cx: &mut VisualTestContext) {
    assert!(
        wait_until(visual_cx, 80, 10, |_| bridge.runtime().is_some()).await,
        "runtime bridge failed to initialize"
    );
}
