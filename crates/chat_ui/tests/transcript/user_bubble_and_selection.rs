use std::sync::Arc;
use std::time::Duration;

use gpui::{
    Modifiers, SharedString, TestAppContext, VisualTestContext, WindowAppearance, point, px,
};
use nmd_base::id::{ChatId, TranscriptItemId};
use nmd_chat_ui::{ChatView, ChatViewEvent};
use nmd_i18n::ResolvedLocale;
use nmd_protocol::chat::{
    ChatPhase, ChatSnapshot, TranscriptItem, UserMessageItem, ViewCursor, ViewSlots,
};
use nmd_protocol::state::ChatWidthPreference;
use parking_lot::Mutex;

use super::common::{assistant_item, init_chat_ui_test, mount_chat_view, user_item};

#[gpui::test]
async fn clicking_transcript_image_then_releasing_or_moving_below_never_selects_text(
    cx: &mut TestAppContext,
) {
    use gpui::MouseButton;
    use nmd_base::id::BlobId;
    use nmd_chat_ui::{ImageByteLoader, ImageLightboxRequest, LoadedImageBytes, clear_image_cache};
    use nmd_protocol::chat::BlobRef;

    const TINY_PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    cx.update(|cx| {
        nmd_ui::init(cx, WindowAppearance::Light);
        nmd_i18n::UiLocale::init(cx, ResolvedLocale::En);
        clear_image_cache(cx);
    });

    let chat_id = ChatId::from("chat-image-click-no-selection");

    let (pane, visual_cx) = cx.add_window_view(|_window, cx| {
        ChatView::new(
            chat_id.clone(),
            "NiuMaDev",
            ChatWidthPreference::Comfortable,
            cx,
        )
    });

    let loader: ImageByteLoader = Arc::new(|_source| {
        Ok(LoadedImageBytes {
            bytes: TINY_PNG.to_vec(),
            media_type: Some("image/png".to_string()),
            reveal_path: None,
            file_stamp: None,
        })
    });

    let lightbox_requests = Arc::new(Mutex::new(Vec::<ImageLightboxRequest>::new()));
    let lightbox_sink = Arc::clone(&lightbox_requests);

    visual_cx.update(|_window, cx| {
        cx.subscribe(&pane, move |_pane, event, _cx| {
            if let ChatViewEvent::OpenImageLightbox(req) = event {
                lightbox_sink.lock().push(req.clone());
            }
        })
        .detach();
    });

    let items = vec![
        TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: TranscriptItemId::from("u-img"),
            turn: 1,
            text: "Inspect this screenshot".to_string(),
            attachments: vec![BlobRef {
                blob_id: BlobId::from("blob-user-thumb"),
                media_type: "image/png".to_string(),
                byte_length: TINY_PNG.len() as u64,
            }],
            references: None,
            created_at_ms: 1_000,
        })),
        assistant_item(
            "a-img",
            1,
            "Intro paragraph above the image.\n\n![Inline Diagram](./diagram.png)\n\nFirst paragraph below the image that must never be accidentally selected.\n\nSecond paragraph further down in the transcript.",
            false,
            1_500,
        ),
    ];

    pane.update(visual_cx, |pane, cx| {
        pane.set_workspace_root(Some(SharedString::from("/repo")));
        pane.set_image_loader(loader);

        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: items.len(),
                    total_items: items.len(),
                },
                items,
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    for _ in 0..40 {
        visual_cx.run_until_parked();
        visual_cx
            .background_executor
            .timer(Duration::from_millis(10))
            .await;

        if visual_cx
            .debug_bounds("assistant-a-img-md-img-1-inline-img-0")
            .is_some()
            && visual_cx.debug_bounds("user-u-img-att-img-0").is_some()
        {
            break;
        }
    }

    let inline_img_bounds = visual_cx
        .debug_bounds("assistant-a-img-md-img-1-inline-img-0")
        .expect("inline markdown image must render");
    let user_thumb_bounds = visual_cx
        .debug_bounds("user-u-img-att-img-0")
        .expect("user attachment thumbnail must render");

    // Pick a point well below the inline image inside the following transcript paragraphs.
    let below_pos = point(
        inline_img_bounds.center().x + px(80.0),
        inline_img_bounds.bottom() + px(70.0),
    );

    // 1. Click the inline image (down + frame + up), then simulate a mouse-up below it (as
    //    happens after clicking the lightbox backdrop to dismiss) and an unpressed mouse-move.
    visual_cx.simulate_mouse_down(
        inline_img_bounds.center(),
        MouseButton::Left,
        Modifiers::none(),
    );

    visual_cx.run_until_parked();

    visual_cx.simulate_mouse_up(
        inline_img_bounds.center(),
        MouseButton::Left,
        Modifiers::none(),
    );

    visual_cx.run_until_parked();

    assert_eq!(
        lightbox_requests.lock().len(),
        1,
        "clicking inline image must request lightbox"
    );

    visual_cx.simulate_mouse_up(below_pos, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    assert_eq!(
        pane.read_with(visual_cx, |p, _| p.selected_text()),
        "",
        "releasing mouse below inline image after opening lightbox must not select transcript text"
    );

    visual_cx.simulate_mouse_move(below_pos, None, Modifiers::none());
    visual_cx.run_until_parked();

    assert_eq!(
        pane.read_with(visual_cx, |p, _| p.selected_text()),
        "",
        "moving unpressed cursor after opening lightbox must not select transcript text"
    );

    // 2. Same check for user bubble thumbnail strip images.
    visual_cx.simulate_mouse_down(
        user_thumb_bounds.center(),
        MouseButton::Left,
        Modifiers::none(),
    );

    visual_cx.run_until_parked();

    visual_cx.simulate_mouse_up(
        user_thumb_bounds.center(),
        MouseButton::Left,
        Modifiers::none(),
    );

    visual_cx.run_until_parked();

    assert_eq!(
        lightbox_requests.lock().len(),
        2,
        "clicking user thumbnail must request lightbox"
    );

    visual_cx.simulate_mouse_up(below_pos, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    assert_eq!(
        pane.read_with(visual_cx, |p, _| p.selected_text()),
        "",
        "releasing mouse below user thumbnail after opening lightbox must not select transcript text"
    );
}

#[gpui::test]
async fn unpressed_mouse_move_never_fabricates_or_extends_selection(cx: &mut TestAppContext) {
    use gpui::MouseButton;

    let (chat_id, pane, visual_cx) =
        mount_chat_view(cx, "chat-released-move-selection", "NiuMaDev");

    let items = vec![
        user_item("u1", 1, "Question", 1_000),
        assistant_item(
            "a1",
            1,
            "Alpha beta gamma delta epsilon.\n\nZeta eta theta iota kappa.",
            false,
            1_500,
        ),
    ];

    pane.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: items.len(),
                    total_items: items.len(),
                },
                items,
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();
    let first_para = pane
        .read_with(visual_cx, |p, _| p.segment_bounds(1, 0))
        .expect("first paragraph bounds");
    let second_para = pane
        .read_with(visual_cx, |p, _| p.segment_bounds(1, 1))
        .expect("second paragraph bounds");

    // Case 1: MouseDown without any dragged selection, followed by an unpressed MouseMove
    // (as if MouseUp were lost) must clear the pending drag instead of selecting text.
    visual_cx.simulate_mouse_down(first_para.center(), MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    visual_cx.simulate_mouse_move(second_para.center(), None, Modifiers::none());
    visual_cx.run_until_parked();

    assert_eq!(
        pane.read_with(visual_cx, |p, _| p.selected_text()),
        "",
        "unpressed MouseMove after an undragged MouseDown must not create a text selection"
    );

    // Case 2: A real drag within paragraph 1, followed by an unpressed MouseMove onto
    // paragraph 2 (lost MouseUp) must preserve the dragged selection without extending it
    // into paragraph 2.
    let drag_start = point(first_para.left() + px(2.0), first_para.center().y);
    let drag_mid = point(first_para.left() + px(50.0), first_para.center().y);
    visual_cx.simulate_mouse_down(drag_start, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_move(drag_mid, Some(MouseButton::Left), Modifiers::none());
    visual_cx.run_until_parked();

    let before_release_move = pane.read_with(visual_cx, |p, _| p.selected_text());
    assert!(
        !before_release_move.is_empty(),
        "real drag must produce a non-empty selection"
    );
    assert!(
        !before_release_move.contains("Zeta"),
        "real drag stayed in first paragraph"
    );

    visual_cx.simulate_mouse_move(second_para.center(), None, Modifiers::none());
    visual_cx.run_until_parked();

    assert_eq!(
        pane.read_with(visual_cx, |p, _| p.selected_text()),
        before_release_move,
        "unpressed MouseMove must preserve existing drag selection without extending to cursor"
    );
}

#[gpui::test]
fn user_bubble_clamps_wrapped_single_paragraph_without_newlines_and_toggles_expand(
    cx: &mut TestAppContext,
) {
    init_chat_ui_test(cx);
    let chat_id = ChatId::from("chat-user-bubble-clamp");

    let (pane, visual_cx) = cx.add_window_view(|_window, cx| {
        ChatView::new(
            chat_id.clone(),
            "NiuMaDev",
            ChatWidthPreference::Comfortable,
            cx,
        )
    });

    let seven_lines = (1..=7)
        .map(|i| format!("Line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let eight_lines = (1..=8)
        .map(|i| format!("Line {i}"))
        .collect::<Vec<_>>()
        .join("\n");

    // Zero newline characters: must wrap across ~12+ visual lines inside the 75% bubble width.
    let single_long_paragraph = "word_segment ".repeat(110).trim().to_string();
    assert!(!single_long_paragraph.contains('\n'));

    let items = vec![
        TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: "u-seven".into(),
            turn: 1,
            text: seven_lines,
            attachments: Vec::new(),
            references: None,
            created_at_ms: 1_750_000_000_000,
        })),
        TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: "u-eight".into(),
            turn: 2,
            text: eight_lines,
            attachments: Vec::new(),
            references: None,
            created_at_ms: 1_750_000_001_000,
        })),
        TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: "u-wrap".into(),
            turn: 3,
            text: single_long_paragraph,
            attachments: Vec::new(),
            references: None,
            created_at_ms: 1_750_000_002_000,
        })),
    ];

    pane.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: items.len(),
                    total_items: items.len(),
                },
                items,
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    title: "User Bubble Clamp".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    // Initial settled render must schedule zero idle animation frames.
    visual_cx.run_until_parked();
    let initial_frames = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();
    assert_eq!(
        initial_frames, 0,
        "initial collapsed user bubbles must not request idle animation frames"
    );

    // 1. Exactly 7 lines: must NOT collapse and must NOT render an expand button.
    let seven_bubble = visual_cx
        .debug_bounds("user-bubble:user-u-seven")
        .expect("7-line user bubble must render");

    assert!(
        visual_cx
            .debug_bounds("user-bubble-expand:user-u-seven")
            .is_none(),
        "7-line user bubble must not show Show more button"
    );
    assert!(
        visual_cx
            .debug_bounds("user-bubble-collapse:user-u-seven")
            .is_none(),
        "7-line user bubble must not show Collapse button"
    );

    // 2. 8 newline-separated lines: must collapse to 7 lines + bottom Show more button.
    let eight_collapsed_bubble = visual_cx
        .debug_bounds("user-bubble:user-u-eight")
        .expect("8-line user bubble must render");
    let eight_expand_btn = visual_cx
        .debug_bounds("user-bubble-expand:user-u-eight")
        .expect("8-line user bubble must render Show more button");

    assert!(
        eight_expand_btn.bottom() <= eight_collapsed_bubble.bottom()
            && eight_expand_btn.top() >= eight_collapsed_bubble.top(),
        "Show more button ({eight_expand_btn:?}) must sit inside 8-line bubble ({eight_collapsed_bubble:?})"
    );

    // 3. Single continuous paragraph with ZERO newlines: must auto-detect >7 wrapped lines.
    let wrap_collapsed_bubble = visual_cx
        .debug_bounds("user-bubble:user-u-wrap")
        .expect("wrapped single-paragraph user bubble must render");

    let wrap_expand_btn = visual_cx
        .debug_bounds("user-bubble-expand:user-u-wrap")
        .expect(
            "single-paragraph user bubble exceeding 7 wrapped lines must show Show more button",
        );

    assert!(
        (f32::from(wrap_collapsed_bubble.size.height)
            - f32::from(eight_collapsed_bubble.size.height))
        .abs()
            <= 2.0,
        "collapsed 7-line height must match regardless of whether overflow came from wrapping ({:?}) or newlines ({:?})",
        wrap_collapsed_bubble.size.height,
        eight_collapsed_bubble.size.height
    );
    assert!(
        wrap_collapsed_bubble.size.height > seven_bubble.size.height,
        "collapsed bubble includes bottom toggle bar height above plain 7-line bubble"
    );

    // 4. Clicking Show more animates smoothly on a critically damped spring and switches button to Collapse.
    visual_cx.simulate_click(wrap_expand_btn.center(), Modifiers::none());
    visual_cx.run_until_parked();
    assert!(
        pane.read_with(visual_cx, |p, _| p.selected_text().is_empty()),
        "clicking Show more must not start a phantom text selection"
    );
    assert!(
        visual_cx
            .debug_bounds("user-bubble-expand:user-u-wrap")
            .is_none(),
        "Show more button must be replaced by Collapse after expanding"
    );

    // Mid-flight (~45ms): spring schedules animation frames and height lies strictly between collapsed and full.
    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(45));
    let mid_expand_frames = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();
    assert!(
        mid_expand_frames > 0,
        "expanding user bubble must schedule animation frames while transitioning"
    );
    let wrap_mid_expand_bubble = visual_cx
        .debug_bounds("user-bubble:user-u-wrap")
        .expect("mid-expand user bubble bounds");

    // Settle expand spring (~300ms total): reaches full expanded height and stops scheduling frames.
    for _ in 0..8 {
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(45));
        let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
        visual_cx.run_until_parked();
    }

    let idle_after_expand = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    assert_eq!(
        idle_after_expand, 0,
        "settled expanded user bubble must schedule zero idle animation frames"
    );
    let wrap_expanded_bubble = visual_cx
        .debug_bounds("user-bubble:user-u-wrap")
        .expect("expanded user bubble bounds");
    let wrap_collapse_btn = visual_cx
        .debug_bounds("user-bubble-collapse:user-u-wrap")
        .expect("expanded user bubble must switch button to Collapse");

    assert!(
        wrap_mid_expand_bubble.size.height > wrap_collapsed_bubble.size.height
            && wrap_mid_expand_bubble.size.height < wrap_expanded_bubble.size.height,
        "mid-expand height ({:?}) must interpolate smoothly between collapsed ({:?}) and expanded ({:?})",
        wrap_mid_expand_bubble.size.height,
        wrap_collapsed_bubble.size.height,
        wrap_expanded_bubble.size.height
    );
    assert!(
        f32::from(wrap_expanded_bubble.size.height - wrap_collapsed_bubble.size.height) > 60.0,
        "expanding wrapped bubble must substantially increase height: collapsed={:?}, expanded={:?}",
        wrap_collapsed_bubble.size.height,
        wrap_expanded_bubble.size.height
    );

    // 5. Clicking Collapse animates smoothly back to the exact 7-line collapsed height and stops ticking.
    visual_cx.simulate_click(wrap_collapse_btn.center(), Modifiers::none());
    visual_cx.run_until_parked();
    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(35));
    let mid_collapse_frames = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();
    assert!(
        mid_collapse_frames > 0,
        "collapsing user bubble must schedule animation frames while transitioning"
    );

    let wrap_mid_collapse_bubble = visual_cx
        .debug_bounds("user-bubble:user-u-wrap")
        .expect("mid-collapse user bubble bounds");

    for _ in 0..8 {
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(45));
        let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
        visual_cx.run_until_parked();
    }

    let idle_after_collapse = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    assert_eq!(
        idle_after_collapse, 0,
        "settled re-collapsed user bubble must schedule zero idle animation frames"
    );
    let wrap_recollapsed_bubble = visual_cx
        .debug_bounds("user-bubble:user-u-wrap")
        .expect("re-collapsed user bubble bounds");

    assert!(
        wrap_mid_collapse_bubble.size.height < wrap_expanded_bubble.size.height
            && wrap_mid_collapse_bubble.size.height > wrap_recollapsed_bubble.size.height,
        "mid-collapse height ({:?}) must interpolate smoothly between expanded ({:?}) and collapsed ({:?})",
        wrap_mid_collapse_bubble.size.height,
        wrap_expanded_bubble.size.height,
        wrap_recollapsed_bubble.size.height
    );
    assert!(
        visual_cx
            .debug_bounds("user-bubble-expand:user-u-wrap")
            .is_some(),
        "re-collapsed bubble must restore Show more button"
    );
    assert!(
        (f32::from(wrap_recollapsed_bubble.size.height)
            - f32::from(wrap_collapsed_bubble.size.height))
        .abs()
            <= 1.0,
        "re-collapsed height ({:?}) must match original collapsed height ({:?})",
        wrap_recollapsed_bubble.size.height,
        wrap_collapsed_bubble.size.height
    );
}

#[gpui::test]
fn user_bubble_recomputes_visual_line_clamp_when_width_changes(cx: &mut TestAppContext) {
    init_chat_ui_test(cx);
    let chat_id = ChatId::from("chat-user-bubble-resize");
    let (pane, visual_cx) = cx.add_window_view(|_window, cx| {
        ChatView::new(chat_id.clone(), "NiuMaDev", ChatWidthPreference::Full, cx)
    });

    // Build a single-paragraph prompt (~5-6 lines wide at 1200px Full, >7 lines at Comfortable).
    let responsive_paragraph = "responsive_token_value ".repeat(26).trim().to_string();
    assert!(!responsive_paragraph.contains('\n'));

    let items = vec![TranscriptItem::UserMessage(Box::new(UserMessageItem {
        id: "u-responsive".into(),
        turn: 1,
        text: responsive_paragraph,
        attachments: Vec::new(),
        references: None,
        created_at_ms: 1_750_000_000_000,
    }))];

    pane.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: items.len(),
                    total_items: items.len(),
                },
                items,
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    title: "Responsive Clamp".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    // Resize wide enough that the paragraph fits in <= 7 wrapped visual lines.
    visual_cx.simulate_resize(gpui::size(px(1400.0), px(720.0)));
    visual_cx.run_until_parked();
    visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("user-bubble:user-u-responsive")
            .is_some(),
        "responsive bubble must render at wide viewport"
    );
    assert!(
        visual_cx
            .debug_bounds("user-bubble-expand:user-u-responsive")
            .is_none(),
        "wide viewport wrapping <= 7 lines must not show Show more"
    );

    // Narrow the viewport so the exact same text wraps past 7 visual lines.
    visual_cx.simulate_resize(gpui::size(px(560.0), px(720.0)));
    visual_cx.run_until_parked();
    visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("user-bubble-expand:user-u-responsive")
            .is_some(),
        "narrow viewport wrapping > 7 lines must automatically collapse and show Show more"
    );

    // Widen back so it fits in <= 7 lines again: button must disappear automatically.
    visual_cx.simulate_resize(gpui::size(px(1400.0), px(720.0)));
    visual_cx.run_until_parked();
    visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("user-bubble-expand:user-u-responsive")
            .is_none(),
        "widening back to <= 7 lines must hide Show more automatically"
    );
}

#[gpui::test]
fn user_bubble_collapsed_clips_selection_bounds_and_auto_expands_on_find(cx: &mut TestAppContext) {
    use nmd_i18n::{ResolvedLocale, translate_for};

    init_chat_ui_test(cx);

    // Verify exact zh-CN and en toggle labels.
    assert_eq!(
        translate_for(ResolvedLocale::ZhCn, "chat.show_more").as_ref(),
        "显示更多"
    );
    assert_eq!(
        translate_for(ResolvedLocale::ZhCn, "chat.collapse_content").as_ref(),
        "收起内容"
    );
    assert_eq!(
        translate_for(ResolvedLocale::En, "chat.show_more").as_ref(),
        "Show more"
    );
    assert_eq!(
        translate_for(ResolvedLocale::En, "chat.collapse_content").as_ref(),
        "Show less"
    );

    let chat_id = ChatId::from("chat-user-bubble-find");

    let (pane, visual_cx) = cx.add_window_view(|_window, cx| {
        ChatView::new(
            chat_id.clone(),
            "NiuMaDev",
            ChatWidthPreference::Comfortable,
            cx,
        )
    });

    let mut lines: Vec<String> = (1..=14).map(|i| format!("User line number {i}")).collect();
    lines[12] = "User line 13 HIDDEN_NEEDLE_LINE_13".to_string();

    let items = vec![TranscriptItem::UserMessage(Box::new(UserMessageItem {
        id: "u-find".into(),
        turn: 1,
        text: lines.join("\n"),
        attachments: Vec::new(),
        references: None,
        created_at_ms: 1_750_000_000_000,
    }))];

    pane.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: items.len(),
                    total_items: items.len(),
                },
                items,
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    title: "User Bubble Find".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();
    visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();

    let collapsed_bubble = visual_cx
        .debug_bounds("user-bubble:user-u-find")
        .expect("collapsed user bubble bounds");

    let expand_btn = visual_cx
        .debug_bounds("user-bubble-expand:user-u-find")
        .expect("14-line user bubble must start collapsed");
    let seg_bounds = pane
        .read_with(visual_cx, |p, _| p.segment_bounds(0, 0))
        .expect("collapsed user text segment must register visible bounds");
    assert!(
        seg_bounds.bottom() <= expand_btn.top(),
        "collapsed text selection bounds ({seg_bounds:?}) must stay strictly above Show more button ({expand_btn:?})"
    );

    // Searching for hidden line 13 must match and auto-expand the user bubble.
    pane.update_in(visual_cx, |pane, window, cx| {
        pane.open_find(window, cx);
        pane.set_find_query("HIDDEN_NEEDLE_LINE_13", cx);
    });
    visual_cx.run_until_parked();

    for _ in 0..8 {
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(45));
        let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
        visual_cx.run_until_parked();
    }

    assert_eq!(
        pane.read_with(visual_cx, |p, _| p.find_match_count()),
        1,
        "Find must locate hidden match inside collapsed user bubble"
    );

    let expanded_bubble = visual_cx
        .debug_bounds("user-bubble:user-u-find")
        .expect("auto-expanded user bubble bounds");

    assert!(
        visual_cx
            .debug_bounds("user-bubble-collapse:user-u-find")
            .is_some(),
        "activating Find match in collapsed user bubble must auto-expand it"
    );
    assert!(
        f32::from(expanded_bubble.size.height - collapsed_bubble.size.height) > 100.0,
        "auto-expanded 14-line bubble ({:?}) must be much taller than collapsed 7-line bubble ({:?})",
        expanded_bubble.size.height,
        collapsed_bubble.size.height
    );
}

#[gpui::test]
fn user_bubble_expand_snaps_immediately_under_reduce_motion(cx: &mut TestAppContext) {
    init_chat_ui_test(cx);
    cx.update(|cx| {
        cx.set_reduce_motion(true);
    });
    let chat_id = ChatId::from("chat-user-bubble-reduce-motion");

    let (pane, visual_cx) = cx.add_window_view(|_window, cx| {
        ChatView::new(
            chat_id.clone(),
            "NiuMaDev",
            ChatWidthPreference::Comfortable,
            cx,
        )
    });

    let long_text = (1..=14)
        .map(|i| format!("Reduce motion line {i}"))
        .collect::<Vec<_>>()
        .join("\n");

    let items = vec![TranscriptItem::UserMessage(Box::new(UserMessageItem {
        id: "u-rm".into(),
        turn: 1,
        text: long_text,
        attachments: Vec::new(),
        references: None,
        created_at_ms: 1_750_000_000_000,
    }))];

    pane.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: items.len(),
                    total_items: items.len(),
                },
                items,
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    title: "Reduce Motion".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();
    let collapsed_bubble = visual_cx
        .debug_bounds("user-bubble:user-u-rm")
        .expect("collapsed bubble bounds");
    let expand_btn = visual_cx
        .debug_bounds("user-bubble-expand:user-u-rm")
        .expect("expand button bounds");
    visual_cx.simulate_click(expand_btn.center(), Modifiers::none());
    visual_cx.run_until_parked();

    // Under reduce_motion, expanding must reach full height immediately with zero animation frames.
    let pending_frames = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    assert_eq!(
        pending_frames, 0,
        "reduce_motion must skip animation frames when expanding user bubble"
    );
    let expanded_bubble = visual_cx
        .debug_bounds("user-bubble:user-u-rm")
        .expect("immediately expanded bubble bounds");

    assert!(
        f32::from(expanded_bubble.size.height - collapsed_bubble.size.height) > 100.0,
        "reduce_motion must snap straight to full expanded height: collapsed={:?}, expanded={:?}",
        collapsed_bubble.size.height,
        expanded_bubble.size.height
    );
}

#[gpui::test]
fn user_bubble_keeps_stable_width_across_expand_and_collapse(cx: &mut TestAppContext) {
    init_chat_ui_test(cx);
    let chat_id = ChatId::from("chat-user-bubble-stable-width");
    let (pane, visual_cx) = cx.add_window_view(|_window, cx| {
        ChatView::new(chat_id.clone(), "NiuMaDev", ChatWidthPreference::Full, cx)
    });

    // Wide viewport so the hidden diagnostic line (~500px) fits without hitting the 75% cap.
    visual_cx.simulate_resize(gpui::size(px(1400.0), px(900.0)));

    let diagnostic_msg = [
        "error: methods `config` and `set_coalesce_ms` are never used",
        "   --> crates\\chat\\src\\view_publisher.rs:155:12",
        "    |",
        " 70 | impl ViewPublisher {",
        "    | ------------------",
        "...",
        "155 |     pub fn config(&self) -> ViewPublisherConfig {",
        "    |            ^^^^^^",
        "...",
        "159 |     pub fn set_coalesce_ms(&mut self, coalesce_ms: u64) {",
        "    |            ^^^^^^^^^^^^^^^",
        "    |",
        "    = note: `-D dead-code` implied by `-D warnings`",
        "    = help: to override `-D warnings` add `#[expect(dead_code)]` or `#[allow(dead_code)]`",
        "",
        "error: could not compile `nmd_chat` (lib) due to 1 previous error",
    ]
    .join("\n");

    let narrow_msg = (1..=10)
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join("\n");

    // > 4 KB remaining text so the large-paste candidate probing branch is exercised.
    let mut large_paste_lines: Vec<String> =
        (1..=260).map(|i| format!("log line {i:03} ok")).collect();
    large_paste_lines[240] =
        "deep hidden line 241 with a noticeably longer diagnostic payload than lines 1..7"
            .to_string();
    let large_paste_msg = large_paste_lines.join("\n");
    assert!(large_paste_msg.len() > 4096);

    let items = vec![
        TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: "u-diag".into(),
            turn: 1,
            text: diagnostic_msg,
            attachments: Vec::new(),
            references: None,
            created_at_ms: 1_750_000_000_000,
        })),
        TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: "u-narrow".into(),
            turn: 2,
            text: narrow_msg,
            attachments: Vec::new(),
            references: None,
            created_at_ms: 1_750_000_001_000,
        })),
        TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: "u-large".into(),
            turn: 3,
            text: large_paste_msg,
            attachments: Vec::new(),
            references: None,
            created_at_ms: 1_750_000_002_000,
        })),
    ];

    pane.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: items.len(),
                    total_items: items.len(),
                },
                items,
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    title: "Stable Bubble Width".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();
    visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();

    // 1. Multi-paragraph diagnostic: hidden line 14 is wider than lines 1..7, yet narrower than 75%.
    let diag_collapsed = visual_cx
        .debug_bounds("user-bubble:user-u-diag")
        .expect("collapsed diagnostic bubble bounds");
    let diag_expand_btn = visual_cx
        .debug_bounds("user-bubble-expand:user-u-diag")
        .expect("diagnostic bubble must start collapsed");

    assert!(
        f32::from(diag_collapsed.size.width) < 1400.0 * 0.70,
        "diagnostic bubble ({:?}) should stay fit-content narrower than the 75% max width",
        diag_collapsed.size.width
    );

    visual_cx.simulate_click(diag_expand_btn.center(), Modifiers::none());
    visual_cx.run_until_parked();
    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(45));
    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();
    let diag_mid_expand = visual_cx
        .debug_bounds("user-bubble:user-u-diag")
        .expect("mid-expand diagnostic bubble bounds");

    for _ in 0..8 {
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(45));
        let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
        visual_cx.run_until_parked();
    }

    let diag_expanded = visual_cx
        .debug_bounds("user-bubble:user-u-diag")
        .expect("expanded diagnostic bubble bounds");
    let diag_collapse_btn = visual_cx
        .debug_bounds("user-bubble-collapse:user-u-diag")
        .expect("expanded diagnostic bubble must show collapse button");

    assert!(
        diag_expanded.size.height > diag_collapsed.size.height + px(40.0),
        "expanding diagnostic bubble must increase height"
    );
    assert!(
        (f32::from(diag_collapsed.size.width) - f32::from(diag_mid_expand.size.width)).abs() <= 0.5
            && (f32::from(diag_collapsed.size.width) - f32::from(diag_expanded.size.width)).abs()
                <= 0.5,
        "diagnostic bubble width must stay constant across expand: collapsed={:?}, mid={:?}, expanded={:?}",
        diag_collapsed.size.width,
        diag_mid_expand.size.width,
        diag_expanded.size.width
    );
    assert!(
        (f32::from(diag_collapsed.origin.x) - f32::from(diag_expanded.origin.x)).abs() <= 0.5,
        "diagnostic bubble left edge must not shift on expand: collapsed={:?}, expanded={:?}",
        diag_collapsed.origin.x,
        diag_expanded.origin.x
    );

    // Collapse back and ensure width stays frozen during and after settling.
    visual_cx.simulate_click(diag_collapse_btn.center(), Modifiers::none());
    visual_cx.run_until_parked();

    for _ in 0..9 {
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(45));
        let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
        visual_cx.run_until_parked();
    }

    let diag_recollapsed = visual_cx
        .debug_bounds("user-bubble:user-u-diag")
        .expect("re-collapsed diagnostic bubble bounds");

    assert!(
        (f32::from(diag_recollapsed.size.width) - f32::from(diag_collapsed.size.width)).abs()
            <= 0.5,
        "diagnostic bubble width must stay constant after collapse: collapsed={:?}, recollapsed={:?}",
        diag_collapsed.size.width,
        diag_recollapsed.size.width
    );

    // 2. Narrow 10-line message: toggle label switch ("Show more" / "Show less") must not shift width.
    let narrow_collapsed = visual_cx
        .debug_bounds("user-bubble:user-u-narrow")
        .expect("collapsed narrow bubble bounds");
    let narrow_expand_btn = visual_cx
        .debug_bounds("user-bubble-expand:user-u-narrow")
        .expect("narrow 10-line bubble must start collapsed");

    assert!(
        f32::from(narrow_collapsed.size.width) < f32::from(diag_collapsed.size.width) * 0.5,
        "narrow 10-line bubble ({:?}) must stay compact compared to diagnostic bubble ({:?})",
        narrow_collapsed.size.width,
        diag_collapsed.size.width
    );

    visual_cx.simulate_click(narrow_expand_btn.center(), Modifiers::none());
    visual_cx.run_until_parked();

    for _ in 0..9 {
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(45));
        let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
        visual_cx.run_until_parked();
    }

    let narrow_expanded = visual_cx
        .debug_bounds("user-bubble:user-u-narrow")
        .expect("expanded narrow bubble bounds");

    assert!(
        (f32::from(narrow_collapsed.size.width) - f32::from(narrow_expanded.size.width)).abs()
            <= 0.5,
        "narrow bubble width must not change between Show more and Show less: collapsed={:?}, expanded={:?}",
        narrow_collapsed.size.width,
        narrow_expanded.size.width
    );

    // 3. Large pasted message (> 4 KB) with a wide line buried at line 241.
    let large_collapsed = visual_cx
        .debug_bounds("user-bubble:user-u-large")
        .expect("collapsed large-paste bubble bounds");
    let large_expand_btn = visual_cx
        .debug_bounds("user-bubble-expand:user-u-large")
        .expect("large-paste bubble must start collapsed");
    visual_cx.simulate_click(large_expand_btn.center(), Modifiers::none());
    visual_cx.run_until_parked();

    for _ in 0..9 {
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(45));
        let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
        visual_cx.run_until_parked();
    }

    let large_expanded = visual_cx
        .debug_bounds("user-bubble:user-u-large")
        .expect("expanded large-paste bubble bounds");

    assert!(
        (f32::from(large_collapsed.size.width) - f32::from(large_expanded.size.width)).abs() <= 0.5,
        "large-paste bubble width must stay constant across expand: collapsed={:?}, expanded={:?}",
        large_collapsed.size.width,
        large_expanded.size.width
    );
}

#[gpui::test]
async fn drag_selection_snaps_to_nearest_char_boundary_while_links_and_double_click_keep_char_hit_test(
    cx: &mut TestAppContext,
) {
    use gpui::{MouseButton, MouseDownEvent, MouseUpEvent};

    let (chat_id, pane, visual_cx) =
        mount_chat_view(cx, "chat-closest-boundary-selection", "NiuMaDev");

    let md = concat!(
        "ABCD\n\n",
        "你好世界\n\n",
        "foo bar [docs](https://zed.dev) end\n\n",
        "Read [mathlink](https://example.com) with $x + 1$"
    );

    let items = vec![
        user_item("u1", 1, "Check selection", 1_000),
        assistant_item("a1", 1, md, false, 1_500),
    ];

    pane.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: items.len(),
                    total_items: items.len(),
                },
                items,
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    let drag_and_read = |visual_cx: &mut VisualTestContext,
                         start: gpui::Point<gpui::Pixels>,
                         end: gpui::Point<gpui::Pixels>| {
        visual_cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
        visual_cx.simulate_mouse_move(end, Some(MouseButton::Left), Modifiers::none());
        visual_cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::none());
        visual_cx.run_until_parked();
        pane.read_with(visual_cx, |p, _| p.selected_text())
    };

    // 1. ASCII paragraph "ABCD" (row 1, segment 0): symmetric midpoint snapping + final char left half.
    let char_a = pane
        .read_with(visual_cx, |p, _| p.segment_range_bounds(1, 0, 0..1))
        .expect("char A bounds");
    let char_b = pane
        .read_with(visual_cx, |p, _| p.segment_range_bounds(1, 0, 1..2))
        .expect("char B bounds");

    let char_d = pane
        .read_with(visual_cx, |p, _| p.segment_range_bounds(1, 0, 3..4))
        .expect("char D bounds");
    let a_left = point(char_a.left() + char_a.size.width * 0.15, char_a.center().y);
    let a_right = point(char_a.left() + char_a.size.width * 0.85, char_a.center().y);
    let b_left = point(char_b.left() + char_b.size.width * 0.1, char_b.center().y);
    let b_right = point(char_b.left() + char_b.size.width * 0.9, char_b.center().y);
    let d_left = point(char_d.left() + char_d.size.width * 0.15, char_d.center().y);
    let d_right = point(char_d.left() + char_d.size.width * 0.85, char_d.center().y);

    // Starting on the right edge of 'A' and ending on the right edge of 'D' selects "BCD" (not "ABC").
    assert_eq!(drag_and_read(visual_cx, a_right, d_right), "BCD");
    // Reverse drag (right-to-left) between the exact same two points is symmetric.
    assert_eq!(drag_and_read(visual_cx, d_right, a_right), "BCD");
    // Ending on the left half of the final character 'D' must not prematurely swallow 'D'.
    assert_eq!(drag_and_read(visual_cx, a_left, d_left), "ABC");
    // Dragging across a single character selects that character cleanly.
    assert_eq!(drag_and_read(visual_cx, b_left, b_right), "B");

    // 2. CJK paragraph "你好世界" (row 1, segment 1): multi-byte UTF-8 midpoint symmetry + final char.
    let cjk_0 = pane
        .read_with(visual_cx, |p, _| p.segment_range_bounds(1, 1, 0..3))
        .expect("你 bounds");
    let cjk_3 = pane
        .read_with(visual_cx, |p, _| p.segment_range_bounds(1, 1, 9..12))
        .expect("界 bounds");

    let cjk_0_left = point(cjk_0.left() + cjk_0.size.width * 0.15, cjk_0.center().y);
    let cjk_0_right = point(cjk_0.left() + cjk_0.size.width * 0.85, cjk_0.center().y);
    let cjk_3_left = point(cjk_3.left() + cjk_3.size.width * 0.15, cjk_3.center().y);
    let cjk_3_right = point(cjk_3.left() + cjk_3.size.width * 0.85, cjk_3.center().y);
    assert_eq!(drag_and_read(visual_cx, cjk_0_right, cjk_3_right), "好世界");
    assert_eq!(drag_and_read(visual_cx, cjk_3_right, cjk_0_right), "好世界");
    assert_eq!(drag_and_read(visual_cx, cjk_0_left, cjk_3_left), "你好世");

    // 3. Double-clicking the right half of the last char 'o' in "foo" still selects "foo" (not " ").
    let foo_last_o = pane
        .read_with(visual_cx, |p, _| p.segment_range_bounds(1, 2, 2..3))
        .expect("last 'o' of foo bounds");
    let foo_o_right = point(
        foo_last_o.left() + foo_last_o.size.width * 0.85,
        foo_last_o.center().y,
    );

    visual_cx.simulate_event(MouseDownEvent {
        button: MouseButton::Left,
        position: foo_o_right,
        modifiers: Modifiers::none(),
        click_count: 2,
        first_mouse: false,
    });

    visual_cx.simulate_event(MouseUpEvent {
        button: MouseButton::Left,
        position: foo_o_right,
        modifiers: Modifiers::none(),
        click_count: 2,
    });

    visual_cx.run_until_parked();

    assert_eq!(
        pane.read_with(visual_cx, |p, _| p.selected_text()),
        "foo",
        "double-clicking right half of last letter of a word must still select the word"
    );

    // 4. Clicking the right half of the last char 's' in "[docs]" still hits the link.
    let docs_last_s = pane
        .read_with(visual_cx, |p, _| p.segment_range_bounds(1, 2, 11..12))
        .expect("last 's' of docs link bounds");
    let docs_s_right = point(
        docs_last_s.left() + docs_last_s.size.width * 0.85,
        docs_last_s.center().y,
    );
    visual_cx.simulate_click(docs_s_right, Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds("transcript-link-menu").is_some(),
        "clicking right half of the last char of a Markdown link must open LinkMenu"
    );

    // 5. Inline-math paragraph (row 1, segment 3): double-click and link clicks keep character hit-testing.
    // Text is "Read mathlink with x + 1".
    let read_last_d = pane
        .read_with(visual_cx, |p, _| p.segment_range_bounds(1, 3, 3..4))
        .expect("last 'd' of Read in inline-math paragraph");
    let read_d_right = point(
        read_last_d.left() + read_last_d.size.width * 0.85,
        read_last_d.center().y,
    );

    visual_cx.simulate_event(MouseDownEvent {
        button: MouseButton::Left,
        position: read_d_right,
        modifiers: Modifiers::none(),
        click_count: 2,
        first_mouse: false,
    });

    visual_cx.simulate_event(MouseUpEvent {
        button: MouseButton::Left,
        position: read_d_right,
        modifiers: Modifiers::none(),
        click_count: 2,
    });

    visual_cx.run_until_parked();

    assert_eq!(
        pane.read_with(visual_cx, |p, _| p.selected_text()),
        "Read",
        "double-clicking right half of word end in inline-math paragraph must select the word"
    );

    let mathlink_last_k = pane
        .read_with(visual_cx, |p, _| p.segment_range_bounds(1, 3, 12..13))
        .expect("last 'k' of mathlink in inline-math paragraph");
    let mathlink_k_right = point(
        mathlink_last_k.left() + mathlink_last_k.size.width * 0.85,
        mathlink_last_k.center().y,
    );
    visual_cx.simulate_click(mathlink_k_right, Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds("transcript-link-menu").is_some(),
        "clicking right half of link end in inline-math paragraph must open LinkMenu"
    );
}
