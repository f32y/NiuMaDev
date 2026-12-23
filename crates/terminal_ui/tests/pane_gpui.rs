use std::thread::sleep;
use std::time::{Duration, Instant};

use gpui::{
    ClipboardItem, Entity, EntityInputHandler, Focusable, KeyDownEvent, Keystroke, Modifiers,
    MouseButton, ScrollDelta, ScrollEvent, ScrollSource, TestAppContext, TouchPhase,
    VisualTestContext, WindowAppearance, point, px,
};
use nmd_protocol::terminal::TerminalPromptPosition;
use nmd_terminal::{
    MockPty, MockPtyController, PtySize, SearchMatchLocation, SessionConfig, TerminalSession,
};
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

#[gpui::test]
fn selection_supports_soft_wrap_unwrap_and_rectangular_block_copy(cx: &mut TestAppContext) {
    let rt = build_runtime();

    let config = TerminalConfig {
        prompt_position: TerminalPromptPosition::Top,
        command_blocks: false,
        ..TerminalConfig::default()
    };

    let (pane, visual_cx, controller, session) = setup_pane(cx, &rt, config, false);

    // Wait for initial resize from GPUI layout before writing predictable rows.
    wait_until(visual_cx, Duration::from_secs(2), |vcx| {
        vcx.read(|cx| pane.read(cx).cursor_ime_bounds().is_some())
    });

    controller.push_output(b"abcdef\r\n123456\r\nABCDEF");

    wait_until(visual_cx, Duration::from_secs(3), |_vcx| {
        session.latest_frame().plain_text().contains("ABCDEF")
    });

    // Full-screen select_all + copy.
    visual_cx.update(|_window, cx| {
        pane.update(cx, |pane, cx| {
            pane.select_all(cx);

            assert!(pane.copy_selection_or_screen(cx));
        });
    });

    let selected = visual_cx.read(|cx| pane.read(cx).extract_selected_text().unwrap_or_default());

    assert!(
        selected.contains("abcdef\n123456\nABCDEF"),
        "got: {selected:?}"
    );

    // Alt + drag rectangular column selection over rows 0..=2, cols 1..=3.
    let origin = visual_cx.read(|cx| pane.read(cx).cursor_ime_bounds().unwrap());
    let cell_w = f32::from(origin.size.width);
    let cell_h = f32::from(origin.size.height);

    // Row 0 starts 2 rows above cursor row (cursor is on row 2 "ABCDEF").
    let row0_y = f32::from(origin.origin.y) - 2.0 * cell_h + cell_h * 0.5;
    let col0_x = f32::from(origin.origin.x) - 6.0 * cell_w;

    let start_pt = point(px(col0_x + 1.5 * cell_w), px(row0_y));
    let end_pt = point(px(col0_x + 3.5 * cell_w), px(row0_y + 2.0 * cell_h));

    visual_cx.simulate_mouse_down(start_pt, MouseButton::Left, Modifiers::alt());
    visual_cx.simulate_mouse_move(end_pt, Some(MouseButton::Left), Modifiers::alt());
    visual_cx.simulate_mouse_up(end_pt, MouseButton::Left, Modifiers::alt());
    visual_cx.run_until_parked();

    let rect_text = visual_cx.read(|cx| pane.read(cx).extract_selected_text().unwrap_or_default());

    assert_eq!(rect_text, "bcd\n234\nBCD");

    session.shutdown();

    drop(rt);
}

#[gpui::test]
fn windows_key_guards_block_ime_dup_and_pass_system_chords_while_tab_reaches_pty(
    cx: &mut TestAppContext,
) {
    let rt = build_runtime();

    let config = TerminalConfig {
        command_blocks: false,
        ..TerminalConfig::default()
    };

    let (pane, visual_cx, controller, session) = setup_pane(cx, &rt, config, false);

    // Focus the terminal pane.
    visual_cx.update(|window, cx| {
        let focus = pane.read(cx).focus_handle(cx);

        window.focus(&focus, cx);
    });

    visual_cx.run_until_parked();

    // 1. KeyDown with prefer_character_input = true must not write to PTY.
    visual_cx.simulate_event(KeyDownEvent {
        keystroke: Keystroke {
            modifiers: Modifiers::default(),
            key: "a".to_string(),
            key_char: Some("a".to_string()),
        },
        is_held: false,
        prefer_character_input: true,
    });

    visual_cx.run_until_parked();

    // 2. Windows Alt+F4 and Alt+Space must pass through without sending ESC sequences.
    #[cfg(target_os = "windows")]
    {
        visual_cx.simulate_event(KeyDownEvent {
            keystroke: Keystroke {
                modifiers: Modifiers::alt(),
                key: "f4".to_string(),
                key_char: None,
            },
            is_held: false,
            prefer_character_input: false,
        });

        visual_cx.simulate_event(KeyDownEvent {
            keystroke: Keystroke {
                modifiers: Modifiers::alt(),
                key: "space".to_string(),
                key_char: None,
            },
            is_held: false,
            prefer_character_input: false,
        });

        visual_cx.run_until_parked();
    }

    sleep(Duration::from_millis(60));

    assert!(
        controller.written_input().is_empty(),
        "guarded key events must not send bytes to the PTY"
    );

    // 3. Tab sends 0x09 to the PTY and keeps focus inside the terminal pane.
    visual_cx.simulate_keystrokes("tab");
    visual_cx.run_until_parked();

    wait_until(visual_cx, Duration::from_secs(2), |_| {
        controller.written_input().contains(&b'\t')
    });

    let still_focused =
        visual_cx.update(|window, cx| pane.read(cx).focus_handle(cx).is_focused(window));

    assert!(
        still_focused,
        "Tab must not move focus away from TerminalPane"
    );

    session.shutdown();

    drop(rt);
}

#[gpui::test]
fn find_bar_searches_across_frozen_command_blocks_and_live_viewport(cx: &mut TestAppContext) {
    let rt = build_runtime();

    let config = TerminalConfig {
        prompt_position: TerminalPromptPosition::Bottom,
        command_blocks: true,
        ..TerminalConfig::default()
    };

    let (pane, visual_cx, controller, session) = setup_pane(cx, &rt, config, true);

    // First OSC 133 cycle establishes shell boundary trust; second cycle freezes a block,
    // followed by a live prompt containing another match.
    controller.push_output(
        b"\x1b]133;A\x07$ \x1b]133;B\x07true\r\n\x1b]133;C\x07\x1b]133;D;0\x07\
          \x1b]133;A\x07$ \x1b]133;B\x07echo needle\r\n\x1b]133;C\x07frozen needle row\r\n\x1b]133;D;0\x07\
          \x1b]133;A\x07$ \x1b]133;B\x07live needle line",
    );

    wait_until(visual_cx, Duration::from_secs(3), |_vcx| {
        !session.block_snapshot().entries().is_empty()
            && session.latest_frame().plain_text().contains("live needle")
    });

    visual_cx.update(|_window, cx| {
        pane.update(cx, |pane, cx| {
            pane.set_find_query("needle", cx);
        });
    });

    visual_cx.run_until_parked();

    let (has_frozen, has_live, total) = visual_cx.read(|cx| {
        let matches = pane.read(cx).find_matches();

        let has_frozen = matches
            .iter()
            .any(|m| matches!(m.location, SearchMatchLocation::FrozenBlock { .. }));

        let has_live = matches
            .iter()
            .any(|m| matches!(m.location, SearchMatchLocation::LiveViewport { .. }));

        (has_frozen, has_live, matches.len())
    });

    assert!(
        total >= 2,
        "expected matches in both frozen block and live screen, got {total}"
    );
    assert!(has_frozen, "expected match inside frozen command block");
    assert!(has_live, "expected match inside live viewport");

    session.shutdown();

    drop(rt);
}

#[gpui::test]
fn kitty_image_release_queue_drains_cleanly_via_window_drop_image(cx: &mut TestAppContext) {
    let rt = build_runtime();

    let config = TerminalConfig {
        command_blocks: false,
        ..TerminalConfig::default()
    };

    let (pane, visual_cx, controller, session) = setup_pane(cx, &rt, config, false);

    // Transmit a 1x1 RGBA Kitty image (id 42) and wait for it to paint & upload.
    controller.push_output(b"\x1b_Ga=T,f=32,s=1,v=1,i=42;AAAAAA==\x1b\\");

    wait_until(visual_cx, Duration::from_secs(3), |_vcx| {
        session
            .latest_frame()
            .placements
            .iter()
            .any(|p| p.image_id == 42)
    });

    // Paint one more frame so `ImageGeneration::mark_uploaded()` has definitely fired.
    visual_cx.run_until_parked();

    // Delete all Kitty images; dropping the uploaded `ImageGeneration` pushes to `ReleaseQueue`,
    // which the detached window task drains through `window.drop_image` with zero leaks.
    controller.push_output(b"\x1b_Ga=d,d=A\x1b\\");

    wait_until(visual_cx, Duration::from_secs(3), |_vcx| {
        session.latest_frame().placements.is_empty()
    });

    visual_cx.run_until_parked();

    assert_eq!(
        visual_cx.read(|cx| pane.read(cx).pending_image_release_count()),
        0,
        "all released Kitty images should have drained through window.drop_image"
    );

    session.shutdown();

    drop(rt);
}

#[gpui::test]
fn block_mode_scrolling_up_during_continuous_output_shows_live_scrollback_not_previous_block(
    cx: &mut TestAppContext,
) {
    let rt = build_runtime();

    let config = TerminalConfig {
        prompt_position: TerminalPromptPosition::Bottom,
        command_blocks: true,
        ..TerminalConfig::default()
    };

    let (pane, visual_cx, controller, session) = setup_pane(cx, &rt, config, true);

    // Wait for initial layout resize so PTY row count is settled.
    wait_until(visual_cx, Duration::from_secs(2), |vcx| {
        vcx.read(|cx| pane.read(cx).cursor_ime_bounds().is_some())
    });

    // Establish OSC 133 trust, freeze 1 previous block, then start a running command (no ;D yet)
    // and emit 200 lines so output spans many screens beyond the viewport height.
    let mut stream = String::from(
        "\x1b]133;A\x07\x1b]133;B\x07\x1b]133;C\x07\x1b]133;D;0\x07\
         \x1b]133;A\x07$ \x1b]133;B\x07echo prev\x1b]133;C\x07\r\nprev-frozen-block\r\n\x1b]133;D;0\x07\
         \x1b]133;A\x07$ \x1b]133;B\x07stream\x1b]133;C\x07\r\n",
    );

    for i in 0..200 {
        stream.push_str(&format!("stream-line-{i:03}\r\n"));
    }

    controller.push_output(stream.as_bytes());

    wait_until(visual_cx, Duration::from_secs(3), |_vcx| {
        let f = session.latest_frame();

        session.block_snapshot().entries().len() == 1
            && f.plain_text().contains("stream-line-199")
            && f.live_scrollback_rows() > 0
    });

    let initial_sb = session.latest_frame().live_scrollback_rows();

    assert!(
        initial_sb >= 100,
        "expected substantial live scrollback for 200 lines, got {initial_sb}"
    );

    // Scroll UP by ~2 screens inside the terminal pane while the command is still running.
    let pane_center = visual_cx.update(|window, _| {
        let b = window.bounds();

        point(
            b.origin.x + b.size.width * 0.5,
            b.origin.y + b.size.height * 0.5,
        )
    });

    for _ in 0..10 {
        visual_cx.simulate_event(ScrollEvent {
            position: pane_center,
            delta: ScrollDelta::Pixels(point(px(0.0), px(200.0))),
            modifiers: Modifiers::default(),
            touch_phase: TouchPhase::Moved,
            source: ScrollSource::default(),
        });

        visual_cx.run_until_parked();
    }

    // Because the live block exposes its full scrollback height, scrolling up ~2000px stays
    // inside the running block's live scrollback and requests an earlier scrollback window
    // instead of jumping straight into the previous frozen block.
    wait_until(visual_cx, Duration::from_secs(3), |_vcx| {
        let f = session.latest_frame();

        f.live_scrollback.start_row < initial_sb.saturating_sub(64)
    });

    // Clicking & double-clicking near the center of the viewport should select a live scrollback
    // `stream-line-...` row, NOT `prev-frozen-block`.
    visual_cx.simulate_mouse_down(pane_center, MouseButton::Left, Modifiers::default());
    visual_cx.simulate_mouse_up(pane_center, MouseButton::Left, Modifiers::default());
    visual_cx.simulate_mouse_down(pane_center, MouseButton::Left, Modifiers::default());
    visual_cx.simulate_mouse_up(pane_center, MouseButton::Left, Modifiers::default());
    visual_cx.run_until_parked();

    // Even simpler and deterministic: drag-select across the middle of the viewport.
    let drag_start = point(px(16.0), pane_center.y);
    let drag_end = point(px(260.0), pane_center.y + px(32.0));

    visual_cx.simulate_mouse_down(drag_start, MouseButton::Left, Modifiers::default());
    visual_cx.simulate_mouse_move(drag_end, Some(MouseButton::Left), Modifiers::default());
    visual_cx.simulate_mouse_up(drag_end, MouseButton::Left, Modifiers::default());
    visual_cx.run_until_parked();

    let selected = visual_cx.read(|cx| pane.read(cx).extract_selected_text().unwrap_or_default());

    assert!(
        selected.contains("stream-line-"),
        "expected scrolled-up viewport to display running block scrollback, got: {selected:?}"
    );
    assert!(
        !selected.contains("prev-frozen-block"),
        "scrolling up inside >1-screen live output must not jump directly to previous block: {selected:?}"
    );
    assert!(
        !selected.contains("stream-line-199"),
        "scrolled-up viewport should show earlier scrollback lines, not the bottom active screen: {selected:?}"
    );

    // Finish the running command and verify live scrollback resets cleanly to 0 while the full
    // 200-line output freezes into block 1.
    controller.push_output(b"\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B\x07");

    wait_until(visual_cx, Duration::from_secs(3), |_vcx| {
        session.block_snapshot().entries().len() == 2
            && session.latest_frame().live_scrollback_rows() == 0
    });

    session.shutdown();

    drop(rt);
}

#[gpui::test]
fn block_action_pill_is_hidden_on_hover_and_toggles_on_click(cx: &mut TestAppContext) {
    let rt = build_runtime();

    let config = TerminalConfig {
        prompt_position: TerminalPromptPosition::Top,
        command_blocks: true,
        ..TerminalConfig::default()
    };

    let (pane, visual_cx, controller, session) = setup_pane(cx, &rt, config, true);

    wait_until(visual_cx, Duration::from_secs(2), |vcx| {
        vcx.read(|cx| pane.read(cx).cursor_ime_bounds().is_some())
    });

    // Establish OSC 133 trust and produce two frozen blocks followed by a live prompt.
    controller.push_output(
        b"\x1b]133;A\x07\x1b]133;B\x07\x1b]133;C\x07\x1b]133;D;0\x07\
          \x1b]133;A\x07$ \x1b]133;B\x07echo first\r\n\x1b]133;C\x07first-output\r\n\x1b]133;D;0\x07\
          \x1b]133;A\x07$ \x1b]133;B\x07echo second\r\n\x1b]133;C\x07second-output\r\n\x1b]133;D;0\x07\
          \x1b]133;A\x07$ \x1b]133;B\x07live-prompt",
    );

    wait_until(visual_cx, Duration::from_secs(3), |_vcx| {
        session.block_snapshot().entries().len() == 2
            && session.latest_frame().plain_text().contains("live-prompt")
    });

    let blocks = session.block_snapshot();
    let first_id = blocks.entries()[0].handle.id();
    let second_id = blocks.entries()[1].handle.id();

    let cursor_rect = visual_cx.read(|cx| pane.read(cx).cursor_ime_bounds().unwrap());
    let cell_h = f32::from(cursor_rect.size.height);

    // Locate block 0, block 1, and the live block vertically in Top alignment.
    let block0_pt = point(px(30.0), px(cell_h));
    let block1_pt = point(px(30.0), px(cell_h * 4.5));
    let live_pt = point(px(30.0), cursor_rect.origin.y + px(cell_h * 0.5));

    // Hidden by default, and hovering over a frozen block keeps it hidden.
    visual_cx.simulate_mouse_move(block0_pt, None, Modifiers::default());
    visual_cx.run_until_parked();

    assert_eq!(visual_cx.read(|cx| pane.read(cx).active_block_id()), None);

    // Single click on block 0 shows its quick-action bar.
    visual_cx.simulate_mouse_down(block0_pt, MouseButton::Left, Modifiers::default());
    visual_cx.simulate_mouse_up(block0_pt, MouseButton::Left, Modifiers::default());
    visual_cx.run_until_parked();

    assert_eq!(
        visual_cx.read(|cx| pane.read(cx).active_block_id()),
        Some(first_id)
    );

    // Clicking block 0 again hides its quick-action bar.
    visual_cx.simulate_mouse_down(block0_pt, MouseButton::Left, Modifiers::default());
    visual_cx.simulate_mouse_up(block0_pt, MouseButton::Left, Modifiers::default());
    visual_cx.run_until_parked();

    assert_eq!(visual_cx.read(|cx| pane.read(cx).active_block_id()), None);

    // Clicking block 0 then clicking block 1 switches active bar to block 1.
    visual_cx.simulate_mouse_down(block0_pt, MouseButton::Left, Modifiers::default());
    visual_cx.simulate_mouse_up(block0_pt, MouseButton::Left, Modifiers::default());
    visual_cx.run_until_parked();

    assert_eq!(
        visual_cx.read(|cx| pane.read(cx).active_block_id()),
        Some(first_id)
    );

    visual_cx.simulate_mouse_down(block1_pt, MouseButton::Left, Modifiers::default());
    visual_cx.simulate_mouse_up(block1_pt, MouseButton::Left, Modifiers::default());
    visual_cx.run_until_parked();

    assert_eq!(
        visual_cx.read(|cx| pane.read(cx).active_block_id()),
        Some(second_id)
    );

    // Clicking the live block hides the active block's bar.
    visual_cx.simulate_mouse_down(live_pt, MouseButton::Left, Modifiers::default());
    visual_cx.simulate_mouse_up(live_pt, MouseButton::Left, Modifiers::default());
    visual_cx.run_until_parked();

    assert_eq!(visual_cx.read(|cx| pane.read(cx).active_block_id()), None);

    // Drag-selecting text on block 0 does not open its quick-action bar.
    let drag_end = point(px(120.0), block0_pt.y);

    visual_cx.simulate_mouse_down(block0_pt, MouseButton::Left, Modifiers::default());
    visual_cx.simulate_mouse_move(drag_end, Some(MouseButton::Left), Modifiers::default());
    visual_cx.simulate_mouse_up(drag_end, MouseButton::Left, Modifiers::default());
    visual_cx.run_until_parked();

    assert_eq!(visual_cx.read(|cx| pane.read(cx).active_block_id()), None);

    session.shutdown();

    drop(rt);
}

#[gpui::test]
fn frozen_block_rows_populate_async_and_paste_command_reaches_pty(cx: &mut TestAppContext) {
    let rt = build_runtime();

    let config = TerminalConfig {
        prompt_position: TerminalPromptPosition::Top,
        command_blocks: true,
        ..TerminalConfig::default()
    };

    let (pane, visual_cx, controller, session) = setup_pane(cx, &rt, config, true);

    wait_until(visual_cx, Duration::from_secs(2), |vcx| {
        vcx.read(|cx| pane.read(cx).cursor_ime_bounds().is_some())
    });

    // Establish OSC 133 trust and freeze one command block.
    controller.push_output(
        b"\x1b]133;A\x07\x1b]133;B\x07\x1b]133;C\x07\x1b]133;D;0\x07\
          \x1b]133;A\x07$ \x1b]133;B\x07echo hello\r\n\x1b]133;C\x07frozen-async-row\r\n\x1b]133;D;0\x07\
          \x1b]133;A\x07$ \x1b]133;B\x07live-ready",
    );

    wait_until(visual_cx, Duration::from_secs(3), |_vcx| {
        session.block_snapshot().entries().len() == 1
            && session.latest_frame().plain_text().contains("live-ready")
    });

    // Paint queues non-blocking background fetches for visible frozen rows; draining parked
    // tasks should populate `FrozenRowCache` asynchronously.
    wait_until(visual_cx, Duration::from_secs(3), |vcx| {
        vcx.read(|cx| pane.read(cx).estimated_ui_memory_bytes().block_ui_bytes > 0)
    });

    // `paste_command_without_executing` encodes and dispatches through the Termio background actor.
    visual_cx.update(|_window, cx| {
        pane.read(cx)
            .paste_command_without_executing("echo one\necho two\n");
    });

    wait_until(visual_cx, Duration::from_secs(3), |_vcx| {
        controller.written_input() == b"echo one; echo two"
    });

    session.shutdown();

    drop(rt);
}

#[gpui::test]
fn screen_copy_without_selection_offloads_tall_viewports_to_background(cx: &mut TestAppContext) {
    let rt = build_runtime();

    let config = TerminalConfig {
        prompt_position: TerminalPromptPosition::Top,
        command_blocks: false,
        ..TerminalConfig::default()
    };

    let (pane, visual_cx, controller, session) = setup_pane(cx, &rt, config, false);

    wait_until(visual_cx, Duration::from_secs(2), |vcx| {
        vcx.read(|cx| pane.read(cx).cursor_ime_bounds().is_some())
    });

    // Grow the PTY past the 64-row threshold without changing the window size.
    session.resize(PtySize {
        cols: 40,
        rows: 72,
        cell_width: 8,
        cell_height: 16,
    });

    controller.push_output(b"tall-screen-top\r\ntall-screen-bottom");

    wait_until(visual_cx, Duration::from_secs(3), |_vcx| {
        let frame = session.latest_frame();

        frame.rows_data.len() > 64 && frame.plain_text().contains("tall-screen-bottom")
    });

    visual_cx.update(|_window, cx| {
        cx.write_to_clipboard(ClipboardItem::new_string("sentinel".to_string()));

        let copied = pane.update(cx, |pane, cx| pane.copy_selection_or_screen(cx));

        assert!(copied);
        // The tall screen copy runs on the background executor, so the clipboard stays untouched
        // until background tasks complete.
        assert_eq!(
            cx.read_from_clipboard()
                .and_then(|item| item.text())
                .as_deref(),
            Some("sentinel")
        );
    });

    wait_until(visual_cx, Duration::from_secs(3), |vcx| {
        vcx.read(|cx| {
            cx.read_from_clipboard()
                .and_then(|item| item.text())
                .is_some_and(|text| {
                    text.contains("tall-screen-top") && text.contains("tall-screen-bottom")
                })
        })
    });

    session.shutdown();

    drop(rt);
}
