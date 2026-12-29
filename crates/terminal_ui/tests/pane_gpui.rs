use std::thread::sleep;
use std::time::{Duration, Instant};

use gpui::{Entity, EntityInputHandler, TestAppContext, VisualTestContext, WindowAppearance};
use nmd_protocol::terminal::TerminalPromptPosition;
use nmd_terminal::{MockPty, MockPtyController, PtySize, SessionConfig, TerminalSession};
use nmd_terminal_ui::{
    TerminalActionLabels, TerminalConfig, TerminalPane, TerminalTheme, bind_terminal_keys,
    create_wake_hook,
};
use tokio::runtime::{Builder, Runtime};

fn build_runtime() -> Runtime {
    Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("tokio test runtime")
}

fn setup_pane<'a>(
    cx: &'a mut TestAppContext,
    rt: &Runtime,
    config: TerminalConfig,
    command_blocks: bool,
) -> (
    Entity<TerminalPane>,
    &'a mut VisualTestContext,
    MockPtyController,
    TerminalSession,
) {
    cx.background_executor.allow_parking();
    cx.update(|cx| {
        nmd_ui::init(cx, WindowAppearance::Dark);
        bind_terminal_keys(cx);
    });
    let (pty, controller) = MockPty::pair();
    let (wake_hook, wake_signal, wake_rx) = create_wake_hook();

    let session_cfg = SessionConfig {
        size: PtySize {
            cols: 40,
            rows: 12,
            cell_width: 8,
            cell_height: 16,
        },
        command_blocks,
        shell_integration: false,
        wake: Some(wake_hook),
        ..SessionConfig::default()
    };
    let (session, events) =
        TerminalSession::from_pty(rt.handle(), pty, session_cfg).expect("mock terminal session");
    let session_clone = session.clone();

    let (pane, visual_cx) = cx.add_window_view(|_window, cx| {
        TerminalPane::new(
            session_clone,
            events,
            Some((wake_signal, wake_rx)),
            config,
            TerminalTheme::default(),
            TerminalActionLabels::default(),
            cx,
        )
    });
    visual_cx.run_until_parked();

    (pane, visual_cx, controller, session)
}

fn wait_until(
    visual_cx: &mut VisualTestContext,
    timeout: Duration,
    mut condition: impl FnMut(&mut VisualTestContext) -> bool,
) {
    let deadline = Instant::now() + timeout;

    while Instant::now() < deadline {
        visual_cx.run_until_parked();
        if condition(visual_cx) {
            return;
        }
        sleep(Duration::from_millis(10));
    }

    visual_cx.run_until_parked();
    assert!(condition(visual_cx), "timed out waiting for terminal state");
}

#[gpui::test]
fn ime_commit_bounds_and_selected_range_follow_cursor_and_bottom_slack(cx: &mut TestAppContext) {
    let rt = build_runtime();

    let config = TerminalConfig {
        prompt_position: TerminalPromptPosition::Bottom,
        command_blocks: false,
        ..TerminalConfig::default()
    };
    let (pane, visual_cx, controller, session) = setup_pane(cx, &rt, config, false);
    controller.push_output(b"prompt> ");
    wait_until(visual_cx, Duration::from_secs(3), |_vcx| {
        session.latest_frame().plain_text().contains("prompt>")
    });

    let bottom_bounds = visual_cx.update(|window, cx| {
        pane.update(cx, |pane, cx| {
            let selected = pane
                .selected_text_range(false, window, cx)
                .expect("Windows IME requires Some(0..0) from selected_text_range");
            assert_eq!(selected.range, 0..0);
            assert!(!selected.reversed);
            let cursor_bounds = pane
                .bounds_for_range(0..0, window.bounds(), window, cx)
                .expect("cursor bounds should be available after paint");

            // Commit UTF-8 CJK text through EntityInputHandler.
            pane.replace_text_in_range(None, "你好世界", window, cx);

            cursor_bounds
        })
    });

    // Bottom prompt position should anchor sparse live content near the lower half of the window.
    let window_height = visual_cx.update(|window, _| f32::from(window.bounds().size.height));

    assert!(
        f32::from(bottom_bounds.origin.y) > window_height * 0.5,
        "bottom-anchored cursor y ({:?}) should sit in the lower half of {window_height}px window",
        bottom_bounds.origin.y
    );

    // Switching to Top prompt position moves cursor bounds back near the top edge.
    visual_cx.update(|_window, cx| {
        pane.update(cx, |pane, cx| {
            let mut next = pane.config().clone();
            next.prompt_position = TerminalPromptPosition::Top;
            pane.set_config(next, cx);
        });
    });

    visual_cx.run_until_parked();

    let top_bounds = visual_cx.update(|window, cx| {
        pane.update(cx, |pane, cx| {
            pane.bounds_for_range(0..0, window.bounds(), window, cx)
                .expect("top-anchored cursor bounds")
        })
    });

    assert!(
        f32::from(top_bounds.origin.y) < f32::from(bottom_bounds.origin.y),
        "top prompt cursor ({:?}) should sit higher than bottom prompt cursor ({:?})",
        top_bounds.origin.y,
        bottom_bounds.origin.y
    );

    // Verify committed IME UTF-8 bytes reached the PTY.
    wait_until(visual_cx, Duration::from_secs(2), |_| {
        controller
            .written_input()
            .windows("你好世界".len())
            .any(|w| w == "你好世界".as_bytes())
    });

    session.shutdown();
    drop(rt);
}
