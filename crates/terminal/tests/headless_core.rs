use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use nmd_base::id::TerminalId;
#[cfg(windows)]
use nmd_terminal::TerminalModes;
use nmd_terminal::{
    ClipboardKind, GhosttyTerminal, KeyAction, KeyInput, MockPty, MouseAction, MouseButton,
    MouseEventInput, OptionAsAlt, PasteOutcome, ProgressState, PtySize, SearchCache,
    SearchMatchLocation, SearchOptions, SelectionMode, SelectionPoint, SelectionRange,
    SessionConfig, TerminalEvent, TerminalEventReceiver, TerminalInitConfig, TerminalKey,
    TerminalModifiers, TerminalRuntimeRegistry, TerminalSession, UnifiedSurface, encode_focus,
    encode_paste, extract_selected_text, format_shell_command_for_input, is_paste_safe,
};
use tokio::runtime::Handle;
use tokio::time::{sleep, timeout};

async fn wait_for_event(
    rx: &mut TerminalEventReceiver,
    mut predicate: impl FnMut(&TerminalEvent) -> bool,
) -> TerminalEvent {
    timeout(Duration::from_secs(5), async {
        loop {
            let event = rx.recv().await.expect("event stream closed unexpectedly");

            if predicate(&event) {
                return event;
            }
        }
    })
    .await
    .expect("timed out waiting for terminal event")
}

#[test]
fn ghostty_native_encoders_callbacks_and_paste_safety() {
    let mut term = GhosttyTerminal::new(TerminalInitConfig {
        cols: 80,
        rows: 24,
        ..TerminalInitConfig::default()
    })
    .unwrap();

    // XTVERSION query (CSI > q) replies with NiuMaDev 3.
    term.write_vt(b"\x1b[>q");

    let reply = String::from_utf8_lossy(&term.take_pty_writes()).into_owned();

    assert!(
        reply.contains("NiuMaDev 3"),
        "unexpected XTVERSION: {reply:?}"
    );

    // OSC 52 clipboard write, OSC 0 title, OSC 7 cwd, OSC 9;4 progress, BEL.
    let clip_b64 = STANDARD.encode("copied text");

    let seq = format!(
        "\x1b]0;Build Tab\x07\
         \x1b]7;file:///C:/projects/demo\x07\
         \x1b]52;c;{clip_b64}\x07\
         \x1b]9;4;1;65\x07\x07"
    );

    term.write_vt(seq.as_bytes());

    assert_eq!(term.take_title_change().as_deref(), Some("Build Tab"));
    assert_eq!(
        term.take_pwd_change().as_deref(),
        Some("file:///C:/projects/demo")
    );
    assert_eq!(
        term.take_clipboard_writes(),
        vec![(ClipboardKind::Standard, "copied text".to_string())]
    );

    let progress = term
        .take_progress_report()
        .expect("expected OSC 9;4 report");

    assert_eq!(progress.state, ProgressState::Set);
    assert_eq!(progress.progress, Some(65));
    assert_eq!(term.take_bell(), 1);

    // Key encoder tracks DECCKM (?1h) automatically from live terminal state.
    let up_key = KeyInput {
        key: TerminalKey::ArrowUp,
        action: KeyAction::Press,
        modifiers: TerminalModifiers::empty(),
        consumed_modifiers: TerminalModifiers::empty(),
        text: None,
        unshifted_codepoint: None,
        composing: false,
    };

    assert_eq!(
        term.encode_key(OptionAsAlt::False, &up_key).as_deref(),
        Some(b"\x1b[A".as_slice())
    );

    term.write_vt(b"\x1b[?1h");

    assert_eq!(
        term.encode_key(OptionAsAlt::False, &up_key).as_deref(),
        Some(b"\x1bOA".as_slice())
    );

    // Mouse encoder tracks SGR (?1000h + ?1006h) directly from terminal state.
    term.write_vt(b"\x1b[?1000h\x1b[?1006h");

    let click = term.encode_mouse(MouseEventInput {
        action: MouseAction::Press,
        button: Some(MouseButton::Left),
        modifiers: TerminalModifiers::empty(),
        col: 4,
        row: 2,
        cols: 80,
        rows: 24,
        cell_width: 8,
        cell_height: 16,
    });

    assert_eq!(click.as_deref(), Some(b"\x1b[<0;5;3M".as_slice()));
    assert_eq!(encode_focus(true), b"\x1b[I");
    assert_eq!(encode_focus(false), b"\x1b[O");

    // Paste safety and bracketed paste framing.
    assert!(is_paste_safe("echo hello"));
    assert!(!is_paste_safe("rm -rf /\n"));
    assert!(!is_paste_safe("safe\x1b[201~evil"));
    assert_eq!(
        encode_paste("hello", true),
        b"\x1b[200~hello\x1b[201~".to_vec()
    );

    // Multiline Send-to-Terminal formatting never appends trailing CR/LF.
    let formatted_plain = format_shell_command_for_input("echo a \\\n  b\necho c\n", false);

    assert_eq!(formatted_plain, b"echo a b; echo c");

    let formatted_bracketed = format_shell_command_for_input("echo a\necho b\n", true);

    assert_eq!(
        formatted_bracketed,
        b"\x1b[200~echo a\necho b\x1b[201~".to_vec()
    );

    // ghostty_terminal_paste rejects multiline paste when mode 2004 is off and allow_unsafe is false.
    assert_eq!(
        term.paste("line1\nline2", true, false),
        PasteOutcome::RejectedUnsafe
    );
    assert!(term.take_pty_writes().is_empty());

    // Enabling bracketed paste mode 2004 allows multiline paste framed safely.
    term.write_vt(b"\x1b[?2004h");

    assert_eq!(
        term.paste("line1\nline2", true, false),
        PasteOutcome::Written
    );
    assert_eq!(term.take_pty_writes(), b"\x1b[200~line1\nline2\x1b[201~");
}

#[test]
fn dual_axis_resize_reflow_trims_trailing_blanks_and_preserves_cursor_on_grow() {
    let mut term = GhosttyTerminal::new(TerminalInitConfig {
        cols: 80,
        rows: 24,
        ..TerminalInitConfig::default()
    })
    .unwrap();

    // Write lines padded with trailing spaces (simulating ConPTY / Zsh RPROMPT).
    for i in 0..20 {
        let line = format!("row-{i:02} content{}\r\n", " ".repeat(40));

        term.write_vt(line.as_bytes());
    }

    // Shrink both columns and rows simultaneously (exercises cols-first, rows-second split).
    term.resize(40, 12, 8, 16)
        .expect("simultaneous cols+rows shrink must not panic or fail");

    assert_eq!(term.cols(), 40);
    assert_eq!(term.rows(), 12);

    // No ghost blank rows should be produced from trimmed trailing whitespace.
    let text = term.format_text(None, false, true).unwrap();

    assert!(text.contains("row-19 content"));
    assert!(
        !text.lines().any(|line| line.is_empty()),
        "narrowing trailing-space rows should not create ghost blank lines: {text:?}"
    );

    // On Windows (ConPTY), growing rows preserves cursor Y inside the viewport.
    let mut grow_term = GhosttyTerminal::new(TerminalInitConfig {
        cols: 80,
        rows: 10,
        ..TerminalInitConfig::default()
    })
    .unwrap();

    for i in 0..15 {
        grow_term.write_vt(format!("line-{i}\r\n").as_bytes());
    }

    let cursor_before = grow_term.active_cursor_row().unwrap();

    grow_term.resize(80, 20, 8, 16).unwrap();

    let cursor_after = grow_term.active_cursor_row().unwrap();

    #[cfg(windows)]
    assert_eq!(
        cursor_after, cursor_before,
        "RESIZE_PULL_SCROLLBACK=false must preserve cursor Y when growing height on Windows"
    );

    let _ = (cursor_before, cursor_after);
}

#[test]
fn blockset_freeze_cross_thread_read_and_budget_eviction() {
    let mut term = GhosttyTerminal::new(TerminalInitConfig {
        cols: 80,
        rows: 24,
        // Small 200 KiB budget so multiple large blocks trigger FIFO eviction.
        block_budget_bytes: 200 * 1024,
        ..TerminalInitConfig::default()
    })
    .unwrap();

    let reader = term.block_reader();

    let mut handles = Vec::new();

    for block_idx in 0..8 {
        for line in 0..80 {
            term.write_vt(format!("block-{block_idx}-line-{line:03}\r\n").as_bytes());
        }

        if let Some(handle) = term.finish_block().unwrap() {
            handles.push(handle);
        }

        term.write_vt(b"\x1b[2J\x1b[3J\x1b[H");
    }

    assert!(!handles.is_empty());
    assert!(
        term.block_count() < handles.len(),
        "budget eviction should drop oldest blocks once 200 KiB budget is exceeded (kept {} of {})",
        term.block_count(),
        handles.len()
    );

    // Newest block is always preserved and readable from another thread via BlockReader.
    let newest = *handles.last().unwrap();
    let reader_clone = reader.clone();

    let plain = thread::spawn(move || {
        let block_ref = reader_clone
            .acquire(newest)
            .expect("newest block must be acquirable from worker thread");

        let palette = reader_clone.palette();
        let row0 = block_ref.read_row(0, &palette).unwrap().unwrap();

        assert!(
            row0.plain_text(block_ref.cols())
                .contains("block-7-line-000")
        );

        block_ref.format_plain().unwrap()
    })
    .join()
    .unwrap();

    assert!(plain.contains("block-7-line-079"));

    // Evicted oldest handle returns None cleanly.
    assert!(reader.acquire(handles[0]).is_none());

    // Dropping terminal closes BlockReader cleanly.
    drop(term);

    assert!(reader.acquire(newest).is_none());
}

#[tokio::test]
async fn mock_session_dirty_row_reuse_cross_block_selection_and_search() {
    let (pty, ctrl) = MockPty::pair();
    let wake_count = Arc::new(AtomicUsize::new(0));
    let wake_counter = Arc::clone(&wake_count);

    let (session, mut events) = TerminalSession::from_pty(
        &Handle::current(),
        pty,
        SessionConfig {
            size: PtySize::new(60, 10, 8, 16),
            command_blocks: true,
            wake: Some(Arc::new(move || {
                wake_counter.fetch_add(1, Ordering::Relaxed);
            })),
            ..SessionConfig::default()
        },
    )
    .unwrap();

    // Prime OSC 133 boundary trust, run two commands, and keep live output on screen.
    let cmd1_b64 = STANDARD.encode("echo alpha");
    let cmd2_b64 = STANDARD.encode("echo beta");

    let stream = format!(
        "\x1b]133;A\x07\x1b]133;B\x07\x1b]133;C\x07\x1b]133;D;0\x07\
         \x1b]7;file:///tmp/project\x07\
         \x1b]133;A\x07$ \x1b]133;B\x07echo alpha\x1b]133;C;cmdline={cmd1_b64}\x07\r\n\
         alpha-needle-one\r\n\
         \x1b]133;D;0\x07\
         \x1b]133;A\x07$ \x1b]133;B\x07echo beta\x1b]133;C;cmdline={cmd2_b64}\x07\r\n\
         beta-needle-two\r\n\
         \x1b]133;D;7\x07\
         \x1b]133;A\x07$ \x1b]133;B\x07live-needle-three"
    );

    ctrl.push_output(stream.as_bytes());

    wait_for_event(&mut events, |event| {
        matches!(event, TerminalEvent::FrameReady)
    })
    .await;

    // Wait briefly for any coalesced frame containing the live prompt.
    let frame1 = timeout(Duration::from_secs(2), async {
        loop {
            let f = session.latest_frame();

            if f.plain_text().contains("live-needle-three") {
                return f;
            }

            let _ = events.recv().await;
        }
    })
    .await
    .expect("live screen should render prompt");

    assert!(wake_count.load(Ordering::Relaxed) > 0);

    // Dirty-row skip test: row 2 has neither cursor nor edits, so writing to row 5
    // must keep row 2's `Arc<SnapshotRow>` pointer identical across frames.
    let row2_before = Arc::clone(&frame1.rows_data[2]);

    ctrl.push_output(b"\x1b[6;1Hbottom-only-update");

    let frame2 = timeout(Duration::from_secs(2), async {
        loop {
            let f = session.latest_frame();

            if f.plain_text().contains("bottom-only-update") {
                return f;
            }

            let _ = events.recv().await;
        }
    })
    .await
    .expect("updated bottom row should publish");

    assert!(
        Arc::ptr_eq(&row2_before, &frame2.rows_data[2]),
        "clean row 2 should reuse the same Arc<SnapshotRow> without re-extracting"
    );

    // Verify 2 frozen command blocks with accurate metadata & exit codes.
    let store = session.block_snapshot();

    assert_eq!(store.entries().len(), 2);
    assert_eq!(
        store.entries()[0].meta.command.as_deref(),
        Some("echo alpha")
    );
    assert_eq!(store.entries()[0].meta.exit_code, Some(0));
    assert_eq!(
        store.entries()[1].meta.command.as_deref(),
        Some("echo beta")
    );
    assert_eq!(store.entries()[1].meta.exit_code, Some(7));

    // Unified cross-block + live search finds matches across both frozen blocks and live screen.
    let mut search = SearchCache::default();

    let hits = search.search(
        "NEEDLE",
        SearchOptions {
            case_sensitive: false,
        },
        &store,
        session.block_reader(),
        &frame2,
    );

    assert_eq!(
        hits.len(),
        3,
        "expected 3 matches across 2 blocks + live screen: {hits:?}"
    );
    assert!(matches!(
        hits[0].location,
        SearchMatchLocation::FrozenBlock { .. }
    ));
    assert!(matches!(
        hits[1].location,
        SearchMatchLocation::FrozenBlock { .. }
    ));
    assert!(matches!(
        hits[2].location,
        SearchMatchLocation::LiveViewport { .. }
    ));

    // Unified cross-block selection spans from block 0 into live viewport.
    let surface = UnifiedSurface::new(&store, session.block_reader(), &frame2);

    let full_range = SelectionRange::new(
        SelectionPoint::new(0, 0),
        SelectionPoint::new(surface.frozen_line_count(), 59),
        SelectionMode::Char,
    );

    let selected = extract_selected_text(&surface, full_range);

    assert!(selected.contains("alpha-needle-one"));
    assert!(selected.contains("beta-needle-two"));
    assert!(selected.contains("live-needle-three"));

    // Keyboard input routed through native KeyEncoder writes to MockPty.
    session.send_key(
        KeyInput {
            key: TerminalKey::Enter,
            action: KeyAction::Press,
            modifiers: TerminalModifiers::empty(),
            consumed_modifiers: TerminalModifiers::empty(),
            text: None,
            unshifted_codepoint: None,
            composing: false,
        },
        OptionAsAlt::False,
    );

    timeout(Duration::from_secs(2), async {
        loop {
            if ctrl.written_input() == b"\r" {
                return;
            }

            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("Enter key should encode to CR on MockPty");

    // Simulate child exit and verify Exited(code) event arrives.
    ctrl.exit(Some(0));

    let exited = wait_for_event(&mut events, |event| {
        matches!(event, TerminalEvent::Exited(_))
    })
    .await;

    assert!(matches!(exited, TerminalEvent::Exited(Some(0))));
    assert!(ctrl.is_closed());
}

#[tokio::test]
async fn block_mode_live_scrollback_window_reuses_rows_under_continuous_output() {
    let (pty, ctrl) = MockPty::pair();

    let (session, mut events) = TerminalSession::from_pty(
        &Handle::current(),
        pty,
        SessionConfig {
            size: PtySize::new(60, 10, 8, 16),
            command_blocks: true,
            ..SessionConfig::default()
        },
    )
    .unwrap();

    // Establish OSC 133 trust, freeze one previous block, then start a long-running command
    // (no ;D yet) that emits 120 lines, well past the 10-row active viewport.
    let mut stream = String::from(
        "\x1b]133;A\x07\x1b]133;B\x07\x1b]133;C\x07\x1b]133;D;0\x07\
         \x1b]133;A\x07$ \x1b]133;B\x07echo prev\x1b]133;C\x07\r\nprev-block-line\r\n\x1b]133;D;0\x07\
         \x1b]133;A\x07$ \x1b]133;B\x07long-cmd\x1b]133;C\x07\r\n",
    );

    for i in 0..120 {
        stream.push_str(&format!("running-line-{i:03}\r\n"));
    }

    ctrl.push_output(stream.as_bytes());

    let frame1 = timeout(Duration::from_secs(3), async {
        loop {
            let f = session.latest_frame();

            if f.plain_text().contains("running-line-119") && f.live_scrollback_rows() >= 100 {
                return f;
            }

            let _ = events.recv().await;
        }
    })
    .await
    .expect("live scrollback should populate during long-running output");

    let sb1 = &frame1.live_scrollback;
    let total_sb1 = frame1.live_scrollback_rows();

    assert!(
        total_sb1 >= 100,
        "expected >=100 scrollback rows, got {total_sb1}"
    );
    assert_eq!(
        sb1.end_row(),
        total_sb1,
        "default tail overscan should end at active boundary"
    );
    assert!(sb1.rows.len() <= 64 && !sb1.rows.is_empty());

    // Request an earlier window starting at row 0 of the running command.
    session.set_live_scrollback_window(Some(0..40));

    let frame2 = timeout(Duration::from_secs(3), async {
        loop {
            let f = session.latest_frame();

            if f.live_scrollback.start_row == 0 && f.live_scrollback.end_row() >= 40 {
                return f;
            }

            let _ = events.recv().await;
        }
    })
    .await
    .expect("requested scrollback window 0..40 should publish");

    let window_text: String = (0..40)
        .filter_map(|row| frame2.live_block_row(row))
        .map(|row| row.plain_text(frame2.cols))
        .collect::<Vec<_>>()
        .join("\n");

    assert!(
        window_text.contains("running-line-000"),
        "expected earliest running output in window 0..40, got: {window_text:?}"
    );
    assert!(
        window_text.contains("running-line-020"),
        "expected middle running output in window 0..40, got: {window_text:?}"
    );

    // Search finds matches inside both the live scrollback window and the active viewport.
    let blocks = session.block_snapshot();

    let mut search = SearchCache::default();

    let hits = search.search(
        "running-line-000",
        SearchOptions {
            case_sensitive: true,
        },
        &blocks,
        session.block_reader(),
        &frame2,
    );

    assert_eq!(hits.len(), 1, "expected match in live scrollback: {hits:?}");
    assert!(matches!(
        hits[0].location,
        SearchMatchLocation::LiveViewport { row } if row < frame2.live_scrollback_rows()
    ));

    // UnifiedSurface spans frozen block + live scrollback + active viewport.
    let surface = UnifiedSurface::new(&blocks, session.block_reader(), &frame2);
    let frozen_lines = surface.frozen_line_count();

    let sel = extract_selected_text(
        &surface,
        SelectionRange::new(
            SelectionPoint::new(0, 0),
            SelectionPoint::new(frozen_lines + 5, 59),
            SelectionMode::Char,
        ),
    );

    assert!(
        sel.contains("prev-block-line"),
        "selection should include frozen block: {sel:?}"
    );
    assert!(
        sel.contains("running-line-000"),
        "selection should include live scrollback row: {sel:?}"
    );

    // Stream additional output while scrolled up at 0..40: cached window rows should be reused
    // (same Arc pointer) and total_scrollback_rows should grow smoothly.
    let row0_before = Arc::clone(frame2.live_scrollback.row_arc(0).unwrap());

    let mut more = String::new();

    for i in 120..150 {
        more.push_str(&format!("running-line-{i:03}\r\n"));
    }

    ctrl.push_output(more.as_bytes());

    let frame3 = timeout(Duration::from_secs(3), async {
        loop {
            let f = session.latest_frame();

            if f.plain_text().contains("running-line-149")
                && f.live_scrollback_rows() >= total_sb1 + 30
            {
                return f;
            }

            let _ = events.recv().await;
        }
    })
    .await
    .expect("continuous output should advance scrollback while scrolled up");

    assert_eq!(frame3.live_scrollback.start_row, 0);
    assert!(
        Arc::ptr_eq(&row0_before, frame3.live_scrollback.row_arc(0).unwrap()),
        "scrolled-up live scrollback rows should be reused without re-extracting"
    );

    // Finish the command: live scrollback resets to 0 and all 150 lines freeze into block 1.
    ctrl.push_output(b"\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B\x07");

    let frame4 = timeout(Duration::from_secs(3), async {
        loop {
            let f = session.latest_frame();
            let b = session.block_snapshot();

            if b.entries().len() == 2 && f.live_scrollback_rows() == 0 {
                return f;
            }

            let _ = events.recv().await;
        }
    })
    .await
    .expect("finishing command should freeze block and clear live scrollback");

    assert_eq!(frame4.live_scrollback_rows(), 0);
    assert!(frame4.live_scrollback.is_empty());

    let frozen = session.block_snapshot();

    let frozen_plain = {
        let block_ref = session
            .block_reader()
            .acquire(frozen.entries()[1].handle)
            .expect("newly frozen block should be readable");

        block_ref.format_plain().unwrap()
    };

    assert!(frozen_plain.contains("running-line-000"));
    assert!(frozen_plain.contains("running-line-149"));

    session.shutdown_and_wait().await;
}

#[tokio::test]
async fn registry_spawn_token_prevents_stale_session_leak() {
    let registry = TerminalRuntimeRegistry::new(Handle::current());
    let id = TerminalId::from("term-race");
    let _token1 = registry.begin_spawn(&id);
    let token2 = registry.begin_spawn(&id);

    assert!(token2 > 1);
    assert_eq!(registry.active_count(), 0);

    let (pty, ctrl) = MockPty::pair();

    let (session, _events) =
        TerminalSession::from_pty(&Handle::current(), pty, SessionConfig::default()).unwrap();

    registry.insert_session(id.clone(), session);

    assert_eq!(registry.active_count(), 1);
    assert!(registry.remove_and_shutdown(&id));
    assert_eq!(registry.active_count(), 0);

    timeout(Duration::from_secs(2), async {
        while !ctrl.is_closed() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("removed session should shut down PTY");
}

#[cfg(windows)]
#[tokio::test]
async fn windows_conpty_passthrough_and_job_object_cleanup() {
    // 1. Spawn cmd.exe through bundled conpty.dll + OpenConsole.exe and verify
    //    OSC 8, OSC 9;4, OSC 133, and Kitty APC passthrough plus clean exit code.
    let (session, mut events) = TerminalSession::spawn_local(
        &Handle::current(),
        SessionConfig {
            shell: Some("powershell.exe".to_string()),
            args: vec![
                "-NoLogo".to_string(),
                "-NoProfile".to_string(),
                "-NonInteractive".to_string(),
                "-Command".to_string(),
                concat!(
                    "$e=[char]27; $b=[char]7; ",
                    "[Console]::Write(\"${e}]0;ConPtyTitle${b}\"); ",
                    "[Console]::Write(\"${e}]8;;https://example.com${b}Link${e}]8;;${b}\"); ",
                    "[Console]::Write(\"${e}]9;4;1;80${b}\"); ",
                    "[Console]::Write(\"${e}_Gf=32,s=1,v=1,a=T,i=42;AAAAAA==${e}\\\"); ",
                    "[Console]::WriteLine('CONPTY_OK'); ",
                    "exit 3"
                )
                .to_string(),
            ],
            shell_integration: false,
            command_blocks: false,
            size: PtySize::new(80, 24, 8, 16),
            ..SessionConfig::default()
        },
    )
    .expect("bundled ConPTY must load and spawn powershell.exe");

    assert!(session.uses_conpty());

    let mut saw_title = false;
    let mut saw_progress = false;
    let mut saw_kitty_image = false;
    let mut saw_exit = None;

    timeout(Duration::from_secs(15), async {
        while let Some(event) = events.recv().await {
            match event {
                TerminalEvent::TitleChanged(title) if title == "ConPtyTitle" => {
                    saw_title = true;
                }
                TerminalEvent::ProgressReport(report)
                    if report.state == ProgressState::Set && report.progress == Some(80) =>
                {
                    saw_progress = true;
                }
                TerminalEvent::ImageDelta(delta) if delta.added.iter().any(|(id, _)| *id == 42) => {
                    saw_kitty_image = true;
                }
                TerminalEvent::Exited(code) => {
                    saw_exit = Some(code);

                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("ConPTY passthrough test timed out");

    let frame = session.latest_frame();

    let has_osc8 = frame.rows_data.iter().any(|row| {
        row.meta
            .hyperlinks
            .iter()
            .any(|span| span.uri == "https://example.com")
    });

    assert!(
        frame.plain_text().contains("CONPTY_OK"),
        "expected CONPTY_OK in output, got: {:?}",
        frame.plain_text()
    );
    assert!(saw_title, "ConPTY must pass through OSC 0 title");
    assert!(has_osc8, "ConPTY must pass through OSC 8 hyperlinks");
    assert!(saw_progress, "ConPTY must pass through OSC 9;4 progress");
    assert!(
        saw_kitty_image,
        "bundled OpenConsole must pass through Kitty graphics APC"
    );
    assert_eq!(saw_exit, Some(Some(3)));

    // 2. Job Object containment test: spawn a sleeping shell with a child process,
    //    verify ProcessTree sees them, then shut down and confirm 0 processes remain.
    let (sleep_session, mut sleep_events) = TerminalSession::spawn_local(
        &Handle::current(),
        SessionConfig {
            shell: Some("powershell.exe".to_string()),
            args: vec![
                "-NoLogo".to_string(),
                "-NoProfile".to_string(),
                "-Command".to_string(),
                "Start-Process -NoNewWindow ping -ArgumentList '127.0.0.1','-n','60'; Start-Sleep -Seconds 60"
                    .to_string(),
            ],
            shell_integration: false,
            command_blocks: false,
            size: PtySize::new(80, 24, 8, 16),
            ..SessionConfig::default()
        },
    )
    .expect("ConPTY job containment shell must spawn");

    let tree = sleep_session
        .process_tree()
        .expect("Windows ConPTY must expose ProcessTree");

    timeout(Duration::from_secs(10), async {
        loop {
            if tree.process_count().unwrap_or(0) >= 2 {
                return;
            }

            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("expected child process to enter Job Object");

    sleep_session.shutdown();

    timeout(Duration::from_secs(10), async {
        while let Some(event) = sleep_events.recv().await {
            if matches!(event, TerminalEvent::Exited(_)) {
                break;
            }
        }

        loop {
            if tree.process_count().unwrap_or(0) == 0 {
                return;
            }

            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("Job Object must terminate shell and all descendants on shutdown");

    let _ = TerminalModes::ALT_SCREEN;
}

#[tokio::test]
async fn output_coalesce_merges_fragmented_git_progress_and_restores_cursor_after_quiet_delay() {
    let (pty, controller) = MockPty::pair();

    let (session, mut events) = TerminalSession::from_pty(
        &Handle::current(),
        pty,
        SessionConfig {
            size: PtySize::new(80, 24, 8, 16),
            command_blocks: false,
            ..SessionConfig::default()
        },
    )
    .expect("mock session");

    // 1. Simulate Git for Windows fragmented progress write: 1-byte leading write
    //    followed immediately by the rest of the line ending in `\r`.
    controller.push_output(b"C");
    controller.push_output(b"ounting objects:   1% (505/50431)\r");

    wait_for_event(&mut events, |event| {
        matches!(event, TerminalEvent::FrameReady)
    })
    .await;

    let coalesced = session.latest_frame();

    assert!(
        coalesced.plain_text().contains("Counting objects:   1%"),
        "1ms coalesce should capture the complete progress line, got: {:?}",
        coalesced.plain_text()
    );
    assert_eq!(
        coalesced.cursor.col, 0,
        "coalesced frame must settle at column 0 instead of mid-line column 1"
    );
    assert!(
        !coalesced.cursor.visible,
        "cursor should remain hidden during active output stream"
    );

    // 2. After 50ms of output silence, a restore frame should make the cursor visible again.
    wait_for_event(&mut events, |event| {
        matches!(event, TerminalEvent::FrameReady) && session.latest_frame().cursor.visible
    })
    .await;

    let restored = session.latest_frame();

    assert!(restored.cursor.visible);
    assert_eq!(restored.cursor.col, 0);

    // 3. Interactive typing echo keeps the cursor visible without hiding.
    session.send_input(b"a".as_slice());

    timeout(Duration::from_secs(1), async {
        while controller.written_input().is_empty() {
            sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("typed input should reach PTY");

    controller.push_output(b"a");

    wait_for_event(&mut events, |event| {
        matches!(event, TerminalEvent::FrameReady) && session.latest_frame().cursor.col == 1
    })
    .await;

    assert!(
        session.latest_frame().cursor.visible,
        "interactive typing echo should keep cursor visible"
    );

    // 4. Command output followed by OSC 133 prompt return immediately restores cursor.
    session.send_input(b"\r".as_slice());

    timeout(Duration::from_secs(1), async {
        while !controller.written_input().contains(&b'\r') {
            sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("enter input should reach PTY");

    controller.push_output(b"done\r\n\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B\x07");

    wait_for_event(&mut events, |event| {
        matches!(event, TerminalEvent::FrameReady)
            && session.latest_frame().plain_text().contains("$")
    })
    .await;

    assert!(
        session.latest_frame().cursor.visible,
        "OSC 133 prompt return should immediately keep cursor visible"
    );

    session.shutdown_and_wait().await;
}

#[tokio::test]
async fn primary_screen_tui_controls_its_cursor_during_background_redraws() {
    let (pty, controller) = MockPty::pair();

    let (session, mut events) =
        TerminalSession::from_pty(&Handle::current(), pty, SessionConfig::default()).unwrap();

    // agy enables bracketed paste and Kitty keyboard flags 1 + 4 on the primary
    // screen. Simulate background redraws without any keyboard input.
    for (output, visible) in [
        (b"\x1b[?2004h\x1b[>5u\x1b[9;3H\x1b[?25h".as_slice(), true),
        (b"\x1b[?2026h\x1b[1;1H-\x1b[9;3H\x1b[?2026l", true),
        // Redraw the input row without repeating mode or visibility sequences.
        (b"\x1b[1;1H|\x1b[9;1H> ", true),
        (b"\x1b[?25l", false),
        (b"\x1b[?25h", true),
        // After the TUI exits, the shell may still have bracketed paste enabled.
        (b"\x1b[<uCounting objects: 1%\r", false),
    ] {
        controller.push_output(output);

        wait_for_event(&mut events, |event| {
            matches!(event, TerminalEvent::FrameReady)
        })
        .await;

        let frame = session.latest_frame();

        assert!(!frame.alt_screen);
        assert_eq!(frame.cursor.visible, visible, "{:?}", output.escape_ascii());
    }

    session.shutdown_and_wait().await;
}
