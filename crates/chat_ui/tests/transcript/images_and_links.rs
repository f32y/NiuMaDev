use std::sync::Arc;
use std::time::Duration;

use gpui::{
    Modifiers, SharedString, TestAppContext, VisualTestContext, WindowAppearance, point, px,
};
use nmd_base::id::{ChatId, ToolCallId, TranscriptItemId};
use nmd_chat_ui::{ChatView, ChatViewEvent, PreparedRow, WorkStep};
use nmd_i18n::ResolvedLocale;
use nmd_protocol::chat::{
    ChatPatch, ChatPhase, ChatSnapshot, ToolCallItem, ToolCallStatus, ToolCallType, ToolLocation,
    TranscriptItem, TurnOutcome, UserMessageItem, ViewCursor, ViewOp, ViewSlots,
};
use nmd_protocol::state::ChatWidthPreference;
use parking_lot::Mutex;

use super::common::{
    assistant_item, click_debug, init_chat_ui_test, mount_chat_view, tool_item, turn_status_item,
    user_item,
};

#[gpui::test]
async fn lightbox_open_source_file_button_and_controls_hint_render_and_emit(
    cx: &mut TestAppContext,
) {
    use std::path::PathBuf;

    use nmd_chat_ui::{
        ImageByteLoader, ImageGalleryItem, ImageLightboxEvent, ImageLightboxRequest,
        ImageLightboxView, ImageSourceRef, LightboxPayload, LoadedImageBytes,
    };

    const TINY_PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    init_chat_ui_test(cx);
    let expected_path = PathBuf::from("/tmp/sample-preview.png");
    let loader_path = expected_path.clone();

    let loader: ImageByteLoader = Arc::new(move |_source| {
        Ok(LoadedImageBytes {
            bytes: TINY_PNG.to_vec(),
            media_type: Some("image/png".to_string()),
            reveal_path: Some(loader_path.clone()),
            file_stamp: None,
        })
    });
    let (lightbox, visual_cx) =
        cx.add_window_view(|_window, cx| ImageLightboxView::new(Some(loader), cx));

    let opened_paths = Arc::new(Mutex::new(Vec::<PathBuf>::new()));
    let revealed_paths = Arc::new(Mutex::new(Vec::<PathBuf>::new()));
    let opened_sink = Arc::clone(&opened_paths);
    let revealed_sink = Arc::clone(&revealed_paths);

    visual_cx.update(|_window, cx| {
        cx.subscribe(&lightbox, move |_lb, event, _cx| match event {
            ImageLightboxEvent::OpenFile(path) => opened_sink.lock().push(path.clone()),
            ImageLightboxEvent::RevealFile(path) => revealed_sink.lock().push(path.clone()),
            _ => {}
        })
        .detach();
    });

    lightbox.update(visual_cx, |lb, cx| {
        lb.open_payload(
            LightboxPayload::Images(ImageLightboxRequest {
                images: vec![ImageGalleryItem::from_source(
                    ImageSourceRef::LocalFile {
                        path: SharedString::from("/tmp/sample-preview.png"),
                    },
                    Some(SharedString::from("sample-preview.png")),
                )],
                initial_index: 0,
            }),
            cx,
        );
    });

    for _ in 0..40 {
        visual_cx.run_until_parked();

        if lightbox.read_with(visual_cx, |lb, _| lb.is_ready()) {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(10))
            .await;
    }

    visual_cx.run_until_parked();
    assert!(
        lightbox.read_with(visual_cx, |lb, _| lb.is_ready()),
        "lightbox must decode local image"
    );
    assert!(
        visual_cx.debug_bounds("lightbox-controls-hint").is_some(),
        "lightbox must render bottom keyboard hint bar"
    );

    let open_bounds = visual_cx
        .debug_bounds("lightbox-open-file")
        .expect("open source file button");
    let reveal_bounds = visual_cx
        .debug_bounds("lightbox-reveal-file")
        .expect("reveal source file button");
    visual_cx.simulate_click(open_bounds.center(), Modifiers::none());
    visual_cx.simulate_click(reveal_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();
    assert_eq!(*opened_paths.lock(), vec![expected_path.clone()]);
    assert_eq!(*revealed_paths.lock(), vec![expected_path]);

    // Data URI images without a backing file must hide source-file actions while keeping the hint bar.
    lightbox.update(visual_cx, |lb, cx| {
        lb.open_payload(
            LightboxPayload::Images(ImageLightboxRequest {
                images: vec![ImageGalleryItem::from_source(
                    ImageSourceRef::data_uri(
                        "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGNgAAIAAAUAAQ2p9AAAAABJRU5ErkJggg==",
                    ),
                    Some(SharedString::from("inline.png")),
                )],
                initial_index: 0,
            }),
            cx,
        );
    });

    for _ in 0..40 {
        visual_cx.run_until_parked();

        if lightbox.read_with(visual_cx, |lb, _| lb.is_ready()) {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(10))
            .await;
    }

    visual_cx.run_until_parked();
    assert!(
        visual_cx.debug_bounds("lightbox-open-file").is_none(),
        "data URI image must not show open source file button"
    );
    assert!(
        visual_cx.debug_bounds("lightbox-controls-hint").is_some(),
        "data URI image must still render bottom hint bar"
    );
}

#[gpui::test]
async fn work_group_read_and_image_view_tools_render_local_image_fallback_previews(
    cx: &mut TestAppContext,
) {
    use nmd_base::id::BlobId;
    use nmd_chat_ui::{
        ImageByteLoader, ImageLightboxRequest, ImageSourceRef, LoadedImageBytes, clear_image_cache,
    };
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

    let chat_id = ChatId::from("chat-read-local-img");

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
        user_item("u1", 1, "Inspect diagram", 1_000),
        TranscriptItem::ToolCall(Box::new(ToolCallItem {
            id: TranscriptItemId::from("t-read"),
            turn: 1,
            tool_call_id: ToolCallId::from("call-read"),
            name: "Read".to_string(),
            title: "Read files".to_string(),
            tool_type: ToolCallType::Read,
            status: ToolCallStatus::Completed,
            input_text: None,
            output_text: None,
            exit_code: None,
            locations: vec![
                ToolLocation {
                    path: "docs/diagram.png".to_string(),
                    line: None,
                },
                ToolLocation {
                    path: "src/lib.rs".to_string(),
                    line: None,
                },
            ],
            diffs: None,
            images: None,
            html_render: None,
            created_at_ms: 1_500,
        })),
        TranscriptItem::ToolCall(Box::new(ToolCallItem {
            id: TranscriptItemId::from("t-read-failed"),
            turn: 1,
            tool_call_id: ToolCallId::from("call-read-failed"),
            name: "Read".to_string(),
            title: "Read missing image".to_string(),
            tool_type: ToolCallType::Read,
            status: ToolCallStatus::Failed,
            input_text: None,
            output_text: None,
            exit_code: None,
            locations: vec![ToolLocation {
                path: "docs/missing.png".to_string(),
                line: None,
            }],
            diffs: None,
            images: None,
            html_render: None,
            created_at_ms: 1_600,
        })),
        TranscriptItem::ToolCall(Box::new(ToolCallItem {
            id: TranscriptItemId::from("t-view-img"),
            turn: 1,
            tool_call_id: ToolCallId::from("call-view-img"),
            name: "view_image".to_string(),
            title: "View mockup".to_string(),
            tool_type: ToolCallType::Other,
            status: ToolCallStatus::Completed,
            input_text: None,
            output_text: None,
            exit_code: None,
            locations: vec![ToolLocation {
                path: "assets/mockup.webp".to_string(),
                line: None,
            }],
            diffs: None,
            images: None,
            html_render: None,
            created_at_ms: 1_700,
        })),
        TranscriptItem::ToolCall(Box::new(ToolCallItem {
            id: TranscriptItemId::from("t-view-blob"),
            turn: 1,
            tool_call_id: ToolCallId::from("call-view-blob"),
            name: "view_image".to_string(),
            title: "View inline blob".to_string(),
            tool_type: ToolCallType::Other,
            status: ToolCallStatus::Completed,
            input_text: None,
            output_text: None,
            exit_code: None,
            locations: vec![ToolLocation {
                path: "assets/ignored.png".to_string(),
                line: None,
            }],
            diffs: None,
            images: Some(vec![BlobRef {
                blob_id: BlobId::from("blob-inline-1"),
                media_type: "image/png".to_string(),
                byte_length: TINY_PNG.len() as u64,
            }]),
            html_render: None,
            created_at_ms: 1_800,
        })),
        assistant_item("a1", 1, "Reviewed.", false, 2_000),
        turn_status_item("s1", 1, TurnOutcome::Completed, 2_100),
    ];
    let total_items = items.len();

    pane.update(visual_cx, |pane, cx| {
        pane.set_image_loader(loader);
        pane.set_workspace_root(Some(SharedString::from("/repo")));

        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: total_items,
                    total_items,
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

    let (work_key, sg_ids, read_ids, gen_ids, blob_step_has_local) =
        pane.read_with(visual_cx, |pane, _| {
            pane.rows()
                .iter()
                .find_map(|row| match row.as_ref() {
                    PreparedRow::WorkGroup(wg) => {
                        let sgs: Vec<SharedString> =
                            wg.semantic_groups.iter().map(|g| g.id.clone()).collect();
                        let mut reads = Vec::new();
                        let mut gens = Vec::new();
                        let mut blob_has_local = false;

                        for step in wg.semantic_groups.iter().flat_map(|g| g.steps.iter()) {
                            match step {
                                WorkStep::Read { id, .. } => reads.push(id.clone()),
                                WorkStep::GenericTool {
                                    id,
                                    images,
                                    local_image_paths,
                                    ..
                                } => {
                                    if !images.is_empty() {
                                        blob_has_local = !local_image_paths.is_empty();
                                    } else if !local_image_paths.is_empty() {
                                        gens.push(id.clone());
                                    }
                                }
                                _ => {}
                            }
                        }

                        Some((wg.key.clone(), sgs, reads, gens, blob_has_local))
                    }
                    _ => None,
                })
                .expect("work group row")
        });

    assert!(
        !blob_step_has_local,
        "tools with inline blobs must not duplicate local image paths"
    );
    assert_eq!(read_ids.len(), 3);
    assert_eq!(gen_ids.len(), 1);

    pane.update(visual_cx, |pane, cx| {
        pane.toggle_work_group(work_key, cx);

        for sg in sg_ids {
            pane.toggle_semantic_group(sg, cx);
        }

        for step_id in &gen_ids {
            pane.toggle_tool_step(step_id.clone(), cx);
        }
    });

    for _ in 0..20 {
        visual_cx.run_until_parked();
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(40));
        visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    }

    visual_cx.run_until_parked();
    assert_eq!(read_ids[0].as_ref(), "work-1-t-read-tool-t-read-read-0");
    assert_eq!(read_ids[1].as_ref(), "work-1-t-read-tool-t-read-read-1");
    assert_eq!(
        read_ids[2].as_ref(),
        "work-1-t-read-tool-t-read-failed-read-0"
    );
    assert_eq!(gen_ids[0].as_ref(), "work-1-t-read-tool-t-view-img");
    let read_thumb = visual_cx
        .debug_bounds("work-1-t-read-tool-t-read-read-0-local-img-0")
        .expect("Read local image thumbnail must render");

    assert!(
        visual_cx
            .debug_bounds("work-1-t-read-tool-t-read-read-1-local-img-0")
            .is_none(),
        "non-image Read file must not render image thumbnail"
    );
    assert!(
        visual_cx
            .debug_bounds("work-1-t-read-tool-t-read-failed-read-0-local-img-0")
            .is_none(),
        "failed Read image must not render image thumbnail"
    );

    let view_img_thumb = visual_cx
        .debug_bounds("work-1-t-read-tool-t-view-img-gen-img-0")
        .expect("view_image local fallback thumbnail must render");
    visual_cx.simulate_click(read_thumb.center(), Modifiers::none());
    visual_cx.simulate_click(view_img_thumb.center(), Modifiers::none());
    visual_cx.run_until_parked();
    let requests = lightbox_requests.lock().clone();
    assert_eq!(requests.len(), 2);

    match &requests[0].images[0].source {
        ImageSourceRef::LocalFile { path } => {
            assert!(path.ends_with("diagram.png"), "unexpected path: {path}");
        }
        other => panic!("expected local file source, got {other:?}"),
    }

    match &requests[1].images[0].source {
        ImageSourceRef::LocalFile { path } => {
            assert!(path.ends_with("mockup.webp"), "unexpected path: {path}");
        }
        other => panic!("expected local file source, got {other:?}"),
    }
}

#[gpui::test]
async fn link_menu_exposes_preview_image_only_for_local_image_links(cx: &mut TestAppContext) {
    use nmd_chat_ui::{ImageLightboxRequest, ImageSourceRef};

    let (chat_id, pane, visual_cx) = mount_chat_view(cx, "chat-link-preview-image", "NiuMaDev");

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

    let markdown = "Check [Diagram](./docs/arch.png), [Source](src/main.rs), and [Remote](https://example.com/pic.png).";

    pane.update(visual_cx, |pane, cx| {
        pane.set_workspace_root(Some(SharedString::from("/repo")));

        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 2,
                    total_items: 2,
                },
                items: vec![
                    user_item("u1", 1, "Show links", 1_000),
                    assistant_item("a1", 1, markdown, false, 1_500),
                ],
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();
    let img_link_bounds = pane
        .read_with(visual_cx, |pane, _| pane.link_bounds("./docs/arch.png"))
        .expect("local image link bounds");
    visual_cx.simulate_click(img_link_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();
    assert!(visual_cx.debug_bounds("transcript-link-menu").is_some());
    click_debug(visual_cx, "link-menu-preview-image");
    assert!(
        visual_cx.debug_bounds("transcript-link-menu").is_none(),
        "clicking Preview image must dismiss link menu"
    );

    let requests = lightbox_requests.lock().clone();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].images[0].source,
        ImageSourceRef::LocalFile {
            path: SharedString::from("/repo/docs/arch.png"),
        }
    );

    // Non-image local file links must not expose Preview image.
    let code_link_bounds = pane
        .read_with(visual_cx, |pane, _| pane.link_bounds("src/main.rs"))
        .expect("code file link bounds");
    visual_cx.simulate_click(code_link_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();
    assert!(visual_cx.debug_bounds("transcript-link-menu").is_some());
    assert!(
        visual_cx.debug_bounds("link-menu-preview-image").is_none(),
        "non-image file link must hide Preview image item"
    );

    visual_cx.simulate_keystrokes("escape");
    visual_cx.run_until_parked();
    assert!(visual_cx.debug_bounds("transcript-link-menu").is_none());

    // External URL links ending with an image extension must not expose local Preview image.
    let ext_link_bounds = pane
        .read_with(visual_cx, |pane, _| {
            pane.link_bounds("https://example.com/pic.png")
        })
        .expect("external image URL link bounds");
    visual_cx.simulate_click(ext_link_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();
    assert!(visual_cx.debug_bounds("transcript-link-menu").is_some());
    assert!(
        visual_cx.debug_bounds("link-menu-preview-image").is_none(),
        "external URL link must hide local Preview image item"
    );
}

#[gpui::test]
async fn right_clicking_transcript_links_opens_and_switches_link_menu(cx: &mut TestAppContext) {
    use gpui::MouseButton;

    let (chat_id, pane, visual_cx) = mount_chat_view(cx, "chat-right-click-links", "NiuMaDev");

    let markdown = "Inspect plain text here.\n\nOpen [Diagram](./docs/arch.png) or visit [Zed](https://zed.dev).";

    pane.update(visual_cx, |pane, cx| {
        pane.set_workspace_root(Some(SharedString::from("/repo")));

        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 2,
                    total_items: 2,
                },
                items: vec![
                    user_item("u1", 1, "Show links", 1_000),
                    assistant_item("a1", 1, markdown, false, 1_500),
                ],
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();
    let local_link_bounds = pane
        .read_with(visual_cx, |pane, _| pane.link_bounds("./docs/arch.png"))
        .expect("local link bounds");
    let ext_link_bounds = pane
        .read_with(visual_cx, |pane, _| pane.link_bounds("https://zed.dev"))
        .expect("external link bounds");

    // 1. Right-click local image link opens LinkMenu with local actions.
    visual_cx.simulate_mouse_down(
        local_link_bounds.center(),
        MouseButton::Right,
        Modifiers::none(),
    );

    visual_cx.simulate_mouse_up(
        local_link_bounds.center(),
        MouseButton::Right,
        Modifiers::none(),
    );

    visual_cx.run_until_parked();
    assert!(visual_cx.debug_bounds("transcript-link-menu").is_some());
    assert!(visual_cx.debug_bounds("link-menu-open-file").is_some());
    assert!(visual_cx.debug_bounds("link-menu-preview-image").is_some());

    // 2. Right-clicking a second link while the first menu is open switches directly to it.
    visual_cx.simulate_mouse_down(
        ext_link_bounds.center(),
        MouseButton::Right,
        Modifiers::none(),
    );

    visual_cx.simulate_mouse_up(
        ext_link_bounds.center(),
        MouseButton::Right,
        Modifiers::none(),
    );

    visual_cx.run_until_parked();
    assert!(visual_cx.debug_bounds("transcript-link-menu").is_some());
    assert!(visual_cx.debug_bounds("link-menu-open-external").is_some());
    assert!(visual_cx.debug_bounds("link-menu-copy-url").is_some());

    // 3. Right-clicking outside links dismisses the open LinkMenu.
    let empty_pos = point(px(12.0), px(12.0));
    visual_cx.simulate_mouse_down(empty_pos, MouseButton::Right, Modifiers::none());
    visual_cx.simulate_mouse_up(empty_pos, MouseButton::Right, Modifiers::none());
    visual_cx.run_until_parked();
    assert!(visual_cx.debug_bounds("transcript-link-menu").is_none());

    // 4. Right-clicking an active text selection keeps the selection, hides the horizontal
    // floating bar, and opens the vertical selection context menu at the cursor.
    let copied_events = Arc::new(Mutex::new(Vec::<String>::new()));
    let copied_sink = Arc::clone(&copied_events);

    visual_cx.update(|_window, cx| {
        cx.subscribe(&pane, move |_pane, event, _cx| {
            if let ChatViewEvent::CopyText(text) = event {
                copied_sink.lock().push(text.to_string());
            }
        })
        .detach();
    });

    let plain_bounds = pane
        .read_with(visual_cx, |pane, _| pane.segment_bounds(1, 0))
        .expect("plain text bounds");
    let drag_start = point(plain_bounds.left() + px(4.0), plain_bounds.center().y);
    let drag_end = point(plain_bounds.right() - px(4.0), plain_bounds.center().y);
    visual_cx.simulate_mouse_down(drag_start, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_move(drag_end, Some(MouseButton::Left), Modifiers::none());
    visual_cx.simulate_mouse_up(drag_end, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("transcript-selection-menu")
            .is_some()
    );
    assert!(
        visual_cx
            .debug_bounds("transcript-selection-context-menu")
            .is_none()
    );

    let selected_before = pane.read_with(visual_cx, |pane, _| pane.selected_text());
    assert!(!selected_before.trim().is_empty());

    let selected_pos = point(plain_bounds.left() + px(36.0), plain_bounds.center().y);
    visual_cx.simulate_mouse_down(selected_pos, MouseButton::Right, Modifiers::none());
    visual_cx.simulate_mouse_up(selected_pos, MouseButton::Right, Modifiers::none());
    visual_cx.run_until_parked();

    assert_eq!(
        pane.read_with(visual_cx, |pane, _| pane.selected_text()),
        selected_before
    );
    assert!(
        visual_cx
            .debug_bounds("transcript-selection-menu")
            .is_none(),
        "horizontal floating toolbar must hide while right-click selection context menu is open"
    );
    assert!(
        visual_cx
            .debug_bounds("transcript-selection-context-menu")
            .is_some()
    );
    assert!(visual_cx.debug_bounds("selection-context-copy").is_some());
    assert!(visual_cx.debug_bounds("selection-context-quote").is_some());

    // 5. Right-clicking a second spot inside the same selection keeps the context menu open.
    let second_pos = point(plain_bounds.left() + px(16.0), plain_bounds.center().y);
    visual_cx.simulate_mouse_down(second_pos, MouseButton::Right, Modifiers::none());
    visual_cx.simulate_mouse_up(second_pos, MouseButton::Right, Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("transcript-selection-context-menu")
            .is_some()
    );

    // 6. Clicking Copy in the selection context menu emits CopyText and dismisses the menu.
    let copy_bounds = visual_cx
        .debug_bounds("selection-context-copy")
        .expect("selection context copy bounds");
    visual_cx.simulate_mouse_down(copy_bounds.center(), MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_up(copy_bounds.center(), MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("transcript-selection-context-menu")
            .is_none()
    );
    assert_eq!(copied_events.lock().as_slice(), &[selected_before]);

    // 7. Right-clicking unselected plain text opens neither LinkMenu nor selection ContextMenu.
    visual_cx.simulate_mouse_down(empty_pos, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_up(empty_pos, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    visual_cx.simulate_mouse_down(selected_pos, MouseButton::Right, Modifiers::none());
    visual_cx.simulate_mouse_up(selected_pos, MouseButton::Right, Modifiers::none());
    visual_cx.run_until_parked();
    assert!(visual_cx.debug_bounds("transcript-link-menu").is_none());
    assert!(
        visual_cx
            .debug_bounds("transcript-selection-context-menu")
            .is_none()
    );
}

#[gpui::test]
fn work_group_keeps_viewed_images_visible_when_expanded(cx: &mut TestAppContext) {
    use std::sync::Arc;

    use nmd_chat_ui::{ImageByteLoader, ImageLightboxRequest, LoadedImageBytes, clear_image_cache};
    use parking_lot::Mutex;

    const TINY_PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0xF8,
        0xCF, 0xC0, 0xF0, 0x1F, 0x00, 0x05, 0x00, 0x01, 0xFF, 0x89, 0x99, 0x3D, 0x1D, 0x00, 0x00,
        0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    init_chat_ui_test(cx);
    cx.update(clear_image_cache);
    let chat_id = ChatId::from("chat-viewed-work-images");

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

    pane.update(visual_cx, |pane, cx| {
        pane.set_workspace_root(Some(SharedString::from("/repo")));
        pane.set_image_loader(loader);

        let mut read_first = tool_item(
            "t-read-1",
            1,
            ToolCallType::Read,
            ToolCallStatus::Completed,
            "Read shot1.png",
            None,
            1_750_000_001_000,
        );

        if let TranscriptItem::ToolCall(tc) = &mut read_first {
            tc.name = "read".to_string();

            tc.locations = vec![
                ToolLocation {
                    path: "docs/shot1.png".to_string(),
                    line: None,
                },
                ToolLocation {
                    path: "docs/shot1.png".to_string(),
                    line: None,
                },
            ];
        }

        let mut view_second = tool_item(
            "t-view-2",
            1,
            ToolCallType::Other,
            ToolCallStatus::Completed,
            "View shot2.png",
            None,
            1_750_000_002_000,
        );

        if let TranscriptItem::ToolCall(tc) = &mut view_second {
            tc.name = "view_image".to_string();
            tc.locations = vec![ToolLocation {
                path: "docs/shot2.png".to_string(),
                line: None,
            }];
        }

        let mut failed_read = tool_item(
            "t-read-fail",
            1,
            ToolCallType::Read,
            ToolCallStatus::Failed,
            "Read missing.png",
            None,
            1_750_000_003_000,
        );

        if let TranscriptItem::ToolCall(tc) = &mut failed_read {
            tc.name = "read".to_string();
            tc.locations = vec![ToolLocation {
                path: "docs/missing.png".to_string(),
                line: None,
            }];
        }

        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 4,
                    total_items: 4,
                },
                items: vec![
                    user_item("u1", 1, "Inspect screenshots", 1_750_000_000_000),
                    read_first,
                    view_second,
                    failed_read,
                ],
                slots: ViewSlots {
                    phase: ChatPhase::Idle,
                    title: "Viewed Images".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();
    visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();

    let work_key = pane.read_with(visual_cx, |pane, _| {
        pane.rows()
            .iter()
            .find_map(|row| match row.as_ref() {
                PreparedRow::WorkGroup(wg) => {
                    assert_eq!(
                        wg.viewed_images.len(),
                        2,
                        "failed reads must be skipped and duplicate paths deduplicated"
                    );
                    Some(wg.key.clone())
                }
                _ => None,
            })
            .expect("work group row")
    });

    let strip_sel: &'static str =
        Box::leak(format!("work-group-viewed-images:{work_key}").into_boxed_str());
    let tile1_sel: &'static str = Box::leak(format!("{work_key}-viewed-1").into_boxed_str());
    assert!(
        visual_cx.debug_bounds(strip_sel).is_some(),
        "collapsed work group must display viewed-images strip"
    );

    let tile1_bounds = visual_cx
        .debug_bounds(tile1_sel)
        .expect("second viewed image tile bounds");
    visual_cx.simulate_click(tile1_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();
    let requests = lightbox_requests.lock().clone();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].images.len(), 2);
    assert_eq!(requests[0].initial_index, 1);

    // Expanding the WorkGroup must keep the viewed-images strip visible below the expanded tree.
    pane.update(visual_cx, |pane, cx| {
        pane.toggle_work_group(work_key.clone(), cx);
    });
    visual_cx.run_until_parked();
    visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();

    let reveal_sel: &'static str =
        Box::leak(format!("work-group-reveal:{work_key}").into_boxed_str());
    let reveal_bounds = visual_cx
        .debug_bounds(reveal_sel)
        .expect("expanded work group tree must be mounted");
    let expanded_strip_bounds = visual_cx
        .debug_bounds(strip_sel)
        .expect("expanding work group must keep viewed-images strip visible");
    assert!(
        reveal_bounds.bottom() <= expanded_strip_bounds.top(),
        "viewed-images strip must sit below the expanded step tree"
    );

    // Collapsing again keeps the strip visible.
    pane.update(visual_cx, |pane, cx| {
        pane.toggle_work_group(work_key, cx);
    });
    visual_cx.run_until_parked();
    visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();
    assert!(
        visual_cx.debug_bounds(strip_sel).is_some(),
        "collapsing work group again must keep viewed-images strip visible"
    );
    cx.update(clear_image_cache);
}

#[gpui::test]
fn markdown_gallery_non_image_file_chip_and_external_click_to_load(cx: &mut TestAppContext) {
    use std::sync::Arc;

    use nmd_chat_ui::{
        ImageByteLoader, ImageLightboxRequest, ImageSourceRef, LoadedImageBytes, clear_image_cache,
    };
    use parking_lot::Mutex;

    const TINY_PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0xF8,
        0xCF, 0xC0, 0xF0, 0x1F, 0x00, 0x05, 0x00, 0x01, 0xFF, 0x89, 0x99, 0x3D, 0x1D, 0x00, 0x00,
        0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    init_chat_ui_test(cx);
    cx.update(clear_image_cache);
    let chat_id = ChatId::from("chat-md-gallery-and-external");

    let (pane, visual_cx) = cx.add_window_view(|_window, cx| {
        ChatView::new(
            chat_id.clone(),
            "NiuMaDev",
            ChatWidthPreference::Comfortable,
            cx,
        )
    });

    let loaded_sources = Arc::new(Mutex::new(Vec::<ImageSourceRef>::new()));
    let loaded_sink = Arc::clone(&loaded_sources);

    let loader: ImageByteLoader = Arc::new(move |source| {
        loaded_sink.lock().push(source.clone());

        Ok(LoadedImageBytes {
            bytes: TINY_PNG.to_vec(),
            media_type: Some("image/png".to_string()),
            reveal_path: None,
            file_stamp: None,
        })
    });

    let lightbox_requests = Arc::new(Mutex::new(Vec::<ImageLightboxRequest>::new()));
    let lightbox_sink = Arc::clone(&lightbox_requests);
    let opened_files = Arc::new(Mutex::new(Vec::<SharedString>::new()));
    let files_sink = Arc::clone(&opened_files);

    visual_cx.update(|_window, cx| {
        cx.subscribe(&pane, move |_pane, event, _cx| match event {
            ChatViewEvent::OpenImageLightbox(req) => lightbox_sink.lock().push(req.clone()),
            ChatViewEvent::OpenFile(path) => files_sink.lock().push(path.clone()),
            _ => {}
        })
        .detach();
    });

    let markdown = concat!(
        "![One](./a.png)\n\n",
        "<img src=\"./b.png\" alt=\"Two\" width=\"240\" height=\"120\">\n\n",
        "![Config](./Cargo.toml)\n\n",
        "![Remote](https://example.com/pic.png)"
    );

    pane.update(visual_cx, |pane, cx| {
        pane.set_workspace_root(Some(SharedString::from("/repo")));
        pane.set_image_loader(loader);

        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 2,
                    total_items: 2,
                },
                items: vec![
                    user_item("u1", 1, "Show assets", 1_750_000_000_000),
                    assistant_item("a1", 1, markdown, false, 1_750_000_001_000),
                ],
                slots: ViewSlots {
                    phase: ChatPhase::Idle,
                    title: "Gallery & External".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();
    visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();

    let row_key = pane.read_with(visual_cx, |pane, _| {
        pane.rows()
            .iter()
            .find_map(|row| match row.as_ref() {
                PreparedRow::AssistantMarkdown(md) => Some(md.key.clone()),
                _ => None,
            })
            .expect("assistant row")
    });

    // External image must NOT be auto-fetched while auto_load_external_images is false.
    assert!(
        !loaded_sources
            .lock()
            .iter()
            .any(|src| matches!(src, ImageSourceRef::RemoteUrl { .. })),
        "external image must not be fetched before user clicks Load image"
    );

    // Non-image local markdown target degrades to clickable file chip (block idx 2).
    let file_chip_sel: &'static str = Box::leak(format!("{row_key}-img-file-2").into_boxed_str());
    let file_chip_bounds = visual_cx
        .debug_bounds(file_chip_sel)
        .expect("non-image markdown target must render as file link chip");
    visual_cx.simulate_click(file_chip_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();
    assert_eq!(
        opened_files.lock().as_slice(),
        &[SharedString::from("/repo/Cargo.toml")]
    );

    // Clicking the second HTML image (block idx 1) opens the unified 2-image message gallery at index 1.
    let img2_sel: &'static str =
        Box::leak(format!("{row_key}-md-img-1-inline-img-0").into_boxed_str());
    let img2_bounds = visual_cx
        .debug_bounds(img2_sel)
        .expect("HTML img with authored width/height must render");
    assert!((f32::from(img2_bounds.size.width) - 240.0).abs() <= 2.0);
    assert!((f32::from(img2_bounds.size.height) - 120.0).abs() <= 2.0);
    visual_cx.simulate_click(img2_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    {
        let reqs = lightbox_requests.lock();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].images.len(), 2);
        assert_eq!(reqs[0].initial_index, 1);
    }

    // Clicking "Load image" on external image card (block idx 3) loads it inline via RemoteUrl.
    let load_btn_sel: &'static str =
        Box::leak(format!("{row_key}-ext-img-load-3").into_boxed_str());
    let load_btn_bounds = visual_cx
        .debug_bounds(load_btn_sel)
        .expect("external image card must expose Load image button");
    visual_cx.simulate_click(load_btn_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();
    visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();

    assert!(
        loaded_sources.lock().iter().any(|src| matches!(
            src,
            ImageSourceRef::RemoteUrl { url } if url.as_ref() == "https://example.com/pic.png"
        )),
        "clicking Load image must fetch RemoteUrl"
    );

    let ext_inline_sel: &'static str =
        Box::leak(format!("{row_key}-md-img-3-inline-img-0").into_boxed_str());
    let ext_inline_bounds = visual_cx
        .debug_bounds(ext_inline_sel)
        .expect("loaded external image must render inline");
    visual_cx.simulate_click(ext_inline_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();
    let reqs = lightbox_requests.lock();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[1].images.len(), 3);
    assert_eq!(reqs[1].initial_index, 2);
    cx.update(clear_image_cache);
}

#[gpui::test]
fn local_image_rewrite_revalidates_without_flicker_or_spurious_redraw(cx: &mut TestAppContext) {
    use std::io::Cursor;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};
    use nmd_chat_ui::{ImageByteLoader, LoadedImageBytes, LocalFileStamp, clear_image_cache};

    fn make_png(w: u32, h: u32) -> Vec<u8> {
        let img = RgbaImage::from_pixel(w, h, Rgba([40, 120, 220, 255]));
        let mut out = Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(img)
            .write_to(&mut out, ImageFormat::Png)
            .expect("encode png");
        out.into_inner()
    }

    init_chat_ui_test(cx);
    cx.update(clear_image_cache);
    let chat_id = ChatId::from("chat-local-rewrite-refresh");

    let (pane, visual_cx) = cx.add_window_view(|_window, cx| {
        ChatView::new(
            chat_id.clone(),
            "NiuMaDev",
            ChatWidthPreference::Comfortable,
            cx,
        )
    });

    let png_v1 = Arc::new(make_png(120, 120));
    let png_v2 = Arc::new(make_png(240, 120));
    let version = Arc::new(AtomicU64::new(1));
    let version_for_loader = Arc::clone(&version);

    let loader: ImageByteLoader = Arc::new(move |_source| {
        let v = version_for_loader.load(Ordering::Acquire);

        let bytes = if v == 1 {
            png_v1.as_ref().clone()
        } else {
            png_v2.as_ref().clone()
        };

        Ok(LoadedImageBytes {
            bytes,
            media_type: Some("image/png".to_string()),
            reveal_path: None,
            file_stamp: Some(LocalFileStamp {
                len: v * 100,
                modified_nanos: u128::from(v),
            }),
        })
    });

    pane.update(visual_cx, |pane, cx| {
        pane.set_workspace_root(Some(SharedString::from("/repo")));
        pane.set_image_loader(loader);

        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 2,
                    total_items: 2,
                },
                items: vec![
                    user_item("u1", 1, "Generate chart", 1_750_000_000_000),
                    assistant_item("a1", 1, "![Chart](./chart.png)", false, 1_750_000_001_000),
                ],
                slots: ViewSlots {
                    phase: ChatPhase::Idle,
                    title: "Rewrite Refresh".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();
    visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();

    let row_key = pane.read_with(visual_cx, |pane, _| {
        pane.rows()
            .iter()
            .find_map(|row| match row.as_ref() {
                PreparedRow::AssistantMarkdown(md) => Some(md.key.clone()),
                _ => None,
            })
            .expect("assistant row")
    });

    let img_sel: &'static str =
        Box::leak(format!("{row_key}-md-img-0-inline-img-0").into_boxed_str());
    let bounds_v1 = visual_cx.debug_bounds(img_sel).expect("v1 chart bounds");
    assert!((f32::from(bounds_v1.size.width) - 120.0).abs() <= 2.0);
    assert!((f32::from(bounds_v1.size.height) - 120.0).abs() <= 2.0);

    // Advance epoch WITHOUT changing file stamp -> background revalidation must NOT trigger a redraw.
    pane.update(visual_cx, |pane, cx| {
        pane.bump_local_media_epoch();
        cx.notify();
    });
    visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    let renders_after_trigger = pane.read_with(visual_cx, |pane, _| pane.render_count());
    visual_cx.run_until_parked();
    visual_cx.update(|window, cx| window.simulate_next_frame(cx));

    assert_eq!(
        pane.read_with(visual_cx, |pane, _| pane.render_count()),
        renders_after_trigger,
        "unchanged local image revalidation must not emit a spurious cx.notify()"
    );

    // Rewrite image on disk (v2: 240x120) and advance epoch via completed Execute tool patch.
    version.store(2, Ordering::Release);

    pane.update(visual_cx, |pane, cx| {
        pane.apply_patches_batch(
            &[ChatPatch {
                chat_id: chat_id.clone(),
                from_revision: 1,
                to_revision: 2,
                ops: vec![ViewOp::SpliceItems {
                    from_index: 2,
                    delete_count: 0,
                    items: vec![tool_item(
                        "t-regen",
                        2,
                        ToolCallType::Execute,
                        ToolCallStatus::Completed,
                        "python plot.py",
                        None,
                        1_750_000_002_000,
                    )],
                }],
            }],
            cx,
        );
    });

    visual_cx.run_until_parked();
    visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();
    let bounds_v2 = visual_cx.debug_bounds(img_sel).expect("v2 chart bounds");

    assert!(
        (f32::from(bounds_v2.size.width) - 240.0).abs() <= 2.0,
        "rewritten local image must refresh to updated dimensions (got {:?})",
        bounds_v2.size
    );
    assert!((f32::from(bounds_v2.size.height) - 120.0).abs() <= 2.0);
    cx.update(clear_image_cache);
}

#[gpui::test]
fn inline_image_context_menu_actions_and_escape_dismiss(cx: &mut TestAppContext) {
    use std::io::Cursor;
    use std::sync::Arc;
    use std::{env, fs, process};

    use gpui::MouseButton;
    use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};
    use nmd_chat_ui::{
        ImageActionNotice, ImageByteLoader, ImageLightboxRequest, LoadedImageBytes,
        clear_image_cache,
    };
    use parking_lot::Mutex;

    fn make_png(w: u32, h: u32) -> Vec<u8> {
        let img = RgbaImage::from_pixel(w, h, Rgba([60, 140, 220, 255]));
        let mut out = Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(img)
            .write_to(&mut out, ImageFormat::Png)
            .expect("encode png");
        out.into_inner()
    }

    init_chat_ui_test(cx);
    cx.update(clear_image_cache);
    let chat_id = ChatId::from("chat-image-context-menu");

    let (pane, visual_cx) = cx.add_window_view(|_window, cx| {
        ChatView::new(
            chat_id.clone(),
            "NiuMaDev",
            ChatWidthPreference::Comfortable,
            cx,
        )
    });

    let png_bytes = Arc::new(make_png(120, 80));
    let png_for_loader = Arc::clone(&png_bytes);

    let loader: ImageByteLoader = Arc::new(move |_source| {
        Ok(LoadedImageBytes {
            bytes: png_for_loader.as_ref().clone(),
            media_type: Some("image/png".to_string()),
            reveal_path: None,
            file_stamp: None,
        })
    });

    let lightbox_requests = Arc::new(Mutex::new(Vec::<ImageLightboxRequest>::new()));
    let copied_texts = Arc::new(Mutex::new(Vec::<SharedString>::new()));
    let opened_files = Arc::new(Mutex::new(Vec::<SharedString>::new()));
    let revealed_files = Arc::new(Mutex::new(Vec::<SharedString>::new()));
    let opened_urls = Arc::new(Mutex::new(Vec::<SharedString>::new()));
    let image_notices = Arc::new(Mutex::new(Vec::<ImageActionNotice>::new()));

    let lightbox_sink = Arc::clone(&lightbox_requests);
    let copy_sink = Arc::clone(&copied_texts);
    let open_file_sink = Arc::clone(&opened_files);
    let reveal_file_sink = Arc::clone(&revealed_files);
    let open_url_sink = Arc::clone(&opened_urls);
    let notice_sink = Arc::clone(&image_notices);

    visual_cx.update(|_window, cx| {
        cx.subscribe(&pane, move |_pane, event, _cx| match event {
            ChatViewEvent::OpenImageLightbox(req) => lightbox_sink.lock().push(req.clone()),
            ChatViewEvent::CopyText(text) => copy_sink.lock().push(text.clone()),
            ChatViewEvent::OpenFile(path) => open_file_sink.lock().push(path.clone()),
            ChatViewEvent::RevealFile(path) => reveal_file_sink.lock().push(path.clone()),
            ChatViewEvent::OpenUrl(url) => open_url_sink.lock().push(url.clone()),
            ChatViewEvent::ImageActionNotice(notice) => notice_sink.lock().push(notice.clone()),
            _ => {}
        })
        .detach();
    });

    let markdown = "![Diagram](./docs/diagram.png)\n\n![Remote](https://example.com/remote.png)";

    pane.update(visual_cx, |pane, cx| {
        pane.set_workspace_root(Some(SharedString::from("/repo")));
        pane.set_image_loader(loader);
        pane.set_auto_load_external_images(true, cx);

        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 2,
                    total_items: 2,
                },
                items: vec![
                    user_item("u1", 1, "Inspect images", 1_750_000_000_000),
                    assistant_item("a1", 1, markdown, false, 1_750_000_001_000),
                ],
                slots: ViewSlots {
                    phase: ChatPhase::Idle,
                    title: "Context Menu".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();
    visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();

    let row_key = pane.read_with(visual_cx, |pane, _| {
        pane.rows()
            .iter()
            .find_map(|row| match row.as_ref() {
                PreparedRow::AssistantMarkdown(md) => Some(md.key.clone()),
                _ => None,
            })
            .expect("assistant row")
    });

    let local_sel: &'static str =
        Box::leak(format!("{row_key}-md-img-0-inline-img-0").into_boxed_str());
    let remote_sel: &'static str =
        Box::leak(format!("{row_key}-md-img-1-inline-img-0").into_boxed_str());
    let local_bounds = visual_cx
        .debug_bounds(local_sel)
        .expect("local inline image bounds");
    let remote_bounds = visual_cx
        .debug_bounds(remote_sel)
        .expect("remote inline image bounds");

    let right_click = |visual_cx: &mut VisualTestContext, pos| {
        visual_cx.simulate_mouse_down(pos, MouseButton::Right, Modifiers::none());
        visual_cx.run_until_parked();
        visual_cx.simulate_mouse_up(pos, MouseButton::Right, Modifiers::none());
        visual_cx.run_until_parked();
    };

    let click_menu_item = |visual_cx: &mut VisualTestContext, selector: &'static str| {
        let bounds = visual_cx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("expected menu item {selector}"));
        visual_cx.simulate_click(bounds.center(), Modifiers::none());
        visual_cx.run_until_parked();
    };

    // 1. Right-click local image -> local menu items shown, URL items hidden.
    right_click(visual_cx, local_bounds.center());

    assert!(
        visual_cx
            .debug_bounds("transcript-image-context-menu")
            .is_some()
    );
    assert!(visual_cx.debug_bounds("image-context-view").is_some());
    assert!(visual_cx.debug_bounds("image-context-copy").is_some());
    assert!(visual_cx.debug_bounds("image-context-save").is_some());
    assert!(visual_cx.debug_bounds("image-context-copy-path").is_some());
    assert!(
        visual_cx
            .debug_bounds("image-context-copy-relative-path")
            .is_some()
    );
    assert!(visual_cx.debug_bounds("image-context-open-file").is_some());
    assert!(
        visual_cx
            .debug_bounds("image-context-reveal-file")
            .is_some()
    );
    assert!(visual_cx.debug_bounds("image-context-copy-url").is_none());
    assert!(visual_cx.debug_bounds("image-context-open-url").is_none());

    // View image opens the unified 2-image Lightbox at index 0 and dismisses menu.
    click_menu_item(visual_cx, "image-context-view");

    assert!(
        visual_cx
            .debug_bounds("transcript-image-context-menu")
            .is_none()
    );
    assert_eq!(lightbox_requests.lock().len(), 1);
    assert_eq!(lightbox_requests.lock()[0].images.len(), 2);
    assert_eq!(lightbox_requests.lock()[0].initial_index, 0);

    // 2. Copy relative path, copy full path, open file, reveal file.
    right_click(visual_cx, local_bounds.center());
    click_menu_item(visual_cx, "image-context-copy-relative-path");

    right_click(visual_cx, local_bounds.center());
    click_menu_item(visual_cx, "image-context-copy-path");

    right_click(visual_cx, local_bounds.center());
    click_menu_item(visual_cx, "image-context-open-file");

    right_click(visual_cx, local_bounds.center());
    click_menu_item(visual_cx, "image-context-reveal-file");

    assert_eq!(
        copied_texts.lock().as_slice(),
        &[
            SharedString::from("docs/diagram.png"),
            SharedString::from("/repo/docs/diagram.png"),
        ]
    );
    assert_eq!(
        opened_files.lock().as_slice(),
        &[SharedString::from("/repo/docs/diagram.png")]
    );
    assert_eq!(
        revealed_files.lock().as_slice(),
        &[SharedString::from("/repo/docs/diagram.png")]
    );

    // 3. Copy image writes clipboard and emits ImageActionNotice::Copied.
    right_click(visual_cx, local_bounds.center());
    click_menu_item(visual_cx, "image-context-copy");

    assert!(
        image_notices
            .lock()
            .iter()
            .any(|notice| matches!(notice, ImageActionNotice::Copied)),
        "copy image must emit Copied notice"
    );
    assert!(
        visual_cx.read_from_clipboard().is_some(),
        "copy image must populate clipboard"
    );

    // 4. Save image prompts for a new path, writes bytes, and emits Saved notice.
    let save_dir = env::temp_dir().join(format!("nmd-image-ctx-save-test-{}", process::id()));

    let _ = fs::remove_dir_all(&save_dir);
    fs::create_dir_all(&save_dir).expect("create temp save dir");
    let target_file = save_dir.join("saved-diagram.png");
    let target_for_prompt = target_file.clone();
    right_click(visual_cx, local_bounds.center());
    click_menu_item(visual_cx, "image-context-save");
    assert!(
        visual_cx.did_prompt_for_new_path(),
        "Save image must invoke native save dialog"
    );

    visual_cx.simulate_new_path_selection(move |_dir| Some(target_for_prompt));
    visual_cx.run_until_parked();

    assert_eq!(
        fs::read(&target_file).expect("read saved image bytes"),
        png_bytes.as_ref().as_slice()
    );
    assert!(
        image_notices.lock().iter().any(|notice| matches!(
            notice,
            ImageActionNotice::Saved(name) if name.as_ref() == "saved-diagram.png"
        )),
        "Save image must emit Saved notice with filename"
    );

    let _ = fs::remove_dir_all(&save_dir);

    // 5. Right-click remote image shows URL items and omits local file items.
    right_click(visual_cx, remote_bounds.center());
    assert!(visual_cx.debug_bounds("image-context-copy-url").is_some());
    assert!(visual_cx.debug_bounds("image-context-open-url").is_some());
    assert!(visual_cx.debug_bounds("image-context-open-file").is_none());
    click_menu_item(visual_cx, "image-context-open-url");
    assert_eq!(
        opened_urls.lock().as_slice(),
        &[SharedString::from("https://example.com/remote.png")]
    );

    // 6. Escape dismisses an open image context menu.
    right_click(visual_cx, remote_bounds.center());

    assert!(
        visual_cx
            .debug_bounds("transcript-image-context-menu")
            .is_some()
    );

    visual_cx.simulate_keystrokes("escape");
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("transcript-image-context-menu")
            .is_none(),
        "Escape must close open image context menu"
    );

    cx.update(clear_image_cache);
}

#[gpui::test]
fn user_bubble_standalone_media_and_collage_layout(cx: &mut TestAppContext) {
    use std::io::Cursor;
    use std::sync::Arc;

    use gpui::MouseButton;
    use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};
    use nmd_base::id::BlobId;
    use nmd_chat_ui::{ImageByteLoader, ImageLightboxRequest, LoadedImageBytes, clear_image_cache};
    use nmd_protocol::chat::BlobRef;
    use parking_lot::Mutex;

    fn make_png(w: u32, h: u32) -> Vec<u8> {
        let img = RgbaImage::from_pixel(w, h, Rgba([90, 160, 210, 255]));
        let mut out = Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(img)
            .write_to(&mut out, ImageFormat::Png)
            .expect("encode png");
        out.into_inner()
    }

    fn make_blob(id: &str, len: u64) -> BlobRef {
        BlobRef {
            blob_id: BlobId::from(id),
            media_type: "image/png".to_string(),
            byte_length: len,
        }
    }

    init_chat_ui_test(cx);
    cx.update(clear_image_cache);
    let chat_id = ChatId::from("chat-user-collage");

    let (pane, visual_cx) = cx.add_window_view(|_window, cx| {
        ChatView::new(
            chat_id.clone(),
            "NiuMaDev",
            ChatWidthPreference::Comfortable,
            cx,
        )
    });

    let wide_png = Arc::new(make_png(640, 320));
    let wide_for_loader = Arc::clone(&wide_png);

    let loader: ImageByteLoader = Arc::new(move |_source| {
        Ok(LoadedImageBytes {
            bytes: wide_for_loader.as_ref().clone(),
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

    let png_len = wide_png.len() as u64;

    let single_image_user = TranscriptItem::UserMessage(Box::new(UserMessageItem {
        id: "u-single".into(),
        turn: 1,
        text: String::new(),
        attachments: vec![make_blob("blob-single", png_len)],
        references: None,
        created_at_ms: 1_750_000_000_000,
    }));

    let mixed_three_user = TranscriptItem::UserMessage(Box::new(UserMessageItem {
        id: "u-collage".into(),
        turn: 2,
        text: "Look at these three screenshots".to_string(),
        attachments: vec![
            make_blob("blob-c0", png_len),
            make_blob("blob-c1", png_len),
            make_blob("blob-c2", png_len),
        ],
        references: None,
        created_at_ms: 1_750_000_001_000,
    }));

    let five_image_user = TranscriptItem::UserMessage(Box::new(UserMessageItem {
        id: "u-five".into(),
        turn: 3,
        text: String::new(),
        attachments: vec![
            make_blob("blob-f0", png_len),
            make_blob("blob-f1", png_len),
            make_blob("blob-f2", png_len),
            make_blob("blob-f3", png_len),
            make_blob("blob-f4", png_len),
        ],
        references: None,
        created_at_ms: 1_750_000_002_000,
    }));

    pane.update(visual_cx, |pane, cx| {
        pane.set_image_loader(loader);

        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 3,
                    total_items: 3,
                },
                items: vec![single_image_user, mixed_three_user, five_image_user],
                slots: ViewSlots {
                    phase: ChatPhase::Idle,
                    title: "User Collage".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();
    visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();

    // 1. Pure single image: media frame exists, text bubble shell is omitted, 2:1 ratio -> 320x160.
    let single_media = visual_cx
        .debug_bounds("user-media:user-u-single")
        .expect("single-image user media block must render");

    assert!(
        visual_cx
            .debug_bounds("user-bubble:user-u-single")
            .is_none(),
        "image-only user message must omit text bubble shell"
    );
    assert!(
        (f32::from(single_media.size.width) - 320.0).abs() <= 4.0,
        "2:1 single image should scale to ~320px width, got {:?}",
        single_media.size
    );
    assert!(
        (f32::from(single_media.size.height) - 160.0).abs() <= 4.0,
        "2:1 single image should preserve natural ratio (~160px height), got {:?}",
        single_media.size
    );

    // Right-clicking the user attachment opens the image context menu.
    let single_tile = visual_cx
        .debug_bounds("user-u-single-att-img-0")
        .expect("single user attachment tile");
    visual_cx.simulate_mouse_down(single_tile.center(), MouseButton::Right, Modifiers::none());
    visual_cx.run_until_parked();
    visual_cx.simulate_mouse_up(single_tile.center(), MouseButton::Right, Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("transcript-image-context-menu")
            .is_some(),
        "right-clicking user attachment must open image context menu"
    );

    visual_cx.simulate_keystrokes("escape");
    visual_cx.run_until_parked();

    // 2. Mixed 3-image message: media collage sits above text bubble; hero left + 2 stacked right.
    let collage_media = visual_cx
        .debug_bounds("user-media:user-u-collage")
        .expect("3-image collage media frame");
    let collage_bubble = visual_cx
        .debug_bounds("user-bubble:user-u-collage")
        .expect("mixed user text bubble");
    assert!(
        collage_media.bottom() <= collage_bubble.top(),
        "media collage must sit above the text bubble"
    );

    let tile0 = visual_cx
        .debug_bounds("user-u-collage-att-img-0")
        .expect("collage hero tile");
    let tile1 = visual_cx
        .debug_bounds("user-u-collage-att-img-1")
        .expect("collage top-right tile");
    let tile2 = visual_cx
        .debug_bounds("user-u-collage-att-img-2")
        .expect("collage bottom-right tile");
    assert!(tile0.right() <= tile1.left());
    assert!(tile1.bottom() <= tile2.top());
    assert!(f32::from(tile0.size.height) > f32::from(tile1.size.height) * 1.5);

    visual_cx.simulate_click(tile2.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert_eq!(lightbox_requests.lock().len(), 1);
    assert_eq!(lightbox_requests.lock()[0].images.len(), 3);
    assert_eq!(lightbox_requests.lock()[0].initial_index, 2);

    // 3. Odd 5-image collage: final lone tile spans full collage width.
    let five_pair_left = visual_cx
        .debug_bounds("user-u-five-att-img-0")
        .expect("5-image pair tile 0");
    let five_lone = visual_cx
        .debug_bounds("user-u-five-att-img-4")
        .expect("5-image final lone tile");

    assert!(
        f32::from(five_lone.size.width) > f32::from(five_pair_left.size.width) * 1.8,
        "odd final collage tile should span full width (lone={:?}, pair={:?})",
        five_lone.size,
        five_pair_left.size
    );

    cx.update(clear_image_cache);
}

#[gpui::test]
fn failed_remote_inline_image_offers_open_in_browser_fallback(cx: &mut TestAppContext) {
    use std::sync::Arc;

    use nmd_chat_ui::{ImageByteLoader, clear_image_cache};
    use parking_lot::Mutex;

    init_chat_ui_test(cx);
    cx.update(clear_image_cache);
    let chat_id = ChatId::from("chat-failed-remote-fallback");

    let (pane, visual_cx) = cx.add_window_view(|_window, cx| {
        ChatView::new(
            chat_id.clone(),
            "NiuMaDev",
            ChatWidthPreference::Comfortable,
            cx,
        )
    });

    let loader: ImageByteLoader = Arc::new(|_source| Err("HTTP 403 Forbidden".to_string()));
    let opened_urls = Arc::new(Mutex::new(Vec::<SharedString>::new()));
    let url_sink = Arc::clone(&opened_urls);

    visual_cx.update(|_window, cx| {
        cx.subscribe(&pane, move |_pane, event, _cx| {
            if let ChatViewEvent::OpenUrl(url) = event {
                url_sink.lock().push(url.clone());
            }
        })
        .detach();
    });

    pane.update(visual_cx, |pane, cx| {
        pane.set_image_loader(loader);
        pane.set_auto_load_external_images(true, cx);

        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 2,
                    total_items: 2,
                },
                items: vec![
                    user_item("u1", 1, "Load remote", 1_750_000_000_000),
                    assistant_item(
                        "a1",
                        1,
                        "![Blocked](https://example.com/blocked.png)",
                        false,
                        1_750_000_001_000,
                    ),
                ],
                slots: ViewSlots {
                    phase: ChatPhase::Idle,
                    title: "Failed Remote".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();
    visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();

    let row_key = pane.read_with(visual_cx, |pane, _| {
        pane.rows()
            .iter()
            .find_map(|row| match row.as_ref() {
                PreparedRow::AssistantMarkdown(md) => Some(md.key.clone()),
                _ => None,
            })
            .expect("assistant row")
    });

    let open_btn_sel: &'static str =
        Box::leak(format!("{row_key}-md-img-0-failed-open-0").into_boxed_str());
    let open_btn_bounds = visual_cx
        .debug_bounds(open_btn_sel)
        .expect("failed remote image must display Open in browser button");
    visual_cx.simulate_click(open_btn_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();
    assert_eq!(
        opened_urls.lock().as_slice(),
        &[SharedString::from("https://example.com/blocked.png")]
    );
    cx.update(clear_image_cache);
}

#[gpui::test]
fn lightbox_save_image_writes_bytes_and_emits_save_success(cx: &mut TestAppContext) {
    use std::io::Cursor;
    use std::sync::Arc;
    use std::{env, fs, process};

    use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};
    use nmd_chat_ui::{
        ImageByteLoader, ImageGalleryItem, ImageLightboxEvent, ImageLightboxRequest,
        ImageLightboxView, ImageSourceRef, LoadedImageBytes,
    };
    use parking_lot::Mutex;

    fn make_png(w: u32, h: u32) -> Vec<u8> {
        let img = RgbaImage::from_pixel(w, h, Rgba([220, 80, 120, 255]));
        let mut out = Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(img)
            .write_to(&mut out, ImageFormat::Png)
            .expect("encode png");
        out.into_inner()
    }

    init_chat_ui_test(cx);
    let png_bytes = Arc::new(make_png(64, 64));
    let png_for_loader = Arc::clone(&png_bytes);

    let loader: ImageByteLoader = Arc::new(move |_source| {
        Ok(LoadedImageBytes {
            bytes: png_for_loader.as_ref().clone(),
            media_type: Some("image/png".to_string()),
            reveal_path: None,
            file_stamp: None,
        })
    });
    let (lightbox, visual_cx) =
        cx.add_window_view(|_window, cx| ImageLightboxView::new(Some(loader), cx));
    let saved_names = Arc::new(Mutex::new(Vec::<SharedString>::new()));
    let saved_sink = Arc::clone(&saved_names);

    visual_cx.update(|_window, cx| {
        cx.subscribe(&lightbox, move |_lb, event, _cx| {
            if let ImageLightboxEvent::SaveSuccess(name) = event {
                saved_sink.lock().push(name.clone());
            }
        })
        .detach();
    });

    lightbox.update(visual_cx, |lb, cx| {
        lb.open_request(
            ImageLightboxRequest {
                images: vec![ImageGalleryItem::from_source(
                    ImageSourceRef::RemoteUrl {
                        url: SharedString::from("https://example.com/preview.png"),
                    },
                    None,
                )],
                initial_index: 0,
            },
            cx,
        );
    });

    visual_cx.run_until_parked();
    visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();
    let save_btn = visual_cx
        .debug_bounds("lightbox-save-image")
        .expect("lightbox toolbar must expose Save image button");
    let save_dir = env::temp_dir().join(format!("nmd-lightbox-save-test-{}", process::id()));

    let _ = fs::remove_dir_all(&save_dir);
    fs::create_dir_all(&save_dir).expect("create temp save dir");
    let target_file = save_dir.join("exported-preview.png");
    let target_for_prompt = target_file.clone();
    visual_cx.simulate_click(save_btn.center(), Modifiers::none());
    visual_cx.run_until_parked();
    assert!(
        visual_cx.did_prompt_for_new_path(),
        "lightbox Save button must open save path dialog"
    );

    visual_cx.simulate_new_path_selection(move |_dir| Some(target_for_prompt));
    visual_cx.run_until_parked();
    assert_eq!(
        fs::read(&target_file).expect("read saved lightbox image"),
        png_bytes.as_ref().as_slice()
    );
    assert_eq!(
        saved_names.lock().as_slice(),
        &[SharedString::from("exported-preview.png")]
    );
    let _ = fs::remove_dir_all(&save_dir);
}
