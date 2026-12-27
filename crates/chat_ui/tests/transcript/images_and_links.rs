use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::{env, fs, process};

use gpui::{Modifiers, MouseButton, SharedString, TestAppContext, VisualTestContext, point, px};
use nmd_base::id::{BlobId, ToolCallId, TranscriptItemId};
use nmd_chat_ui::{
    ChatViewEvent, ImageActionNotice, ImageByteLoader, ImageGalleryItem, ImageLightboxEvent,
    ImageLightboxRequest, ImageLightboxView, ImageSourceRef, LightboxPayload, LoadedImageBytes,
    LocalFileStamp, PreparedRow, WorkStep, clear_image_cache,
};
use nmd_protocol::chat::{
    BlobRef, ChatPhase, ToolCallItem, ToolCallStatus, ToolCallType, ToolLocation, TranscriptItem,
    TurnOutcome, UserMessageItem, ViewOp,
};
use parking_lot::Mutex;

use super::common::{
    ChatViewHarness, TINY_PNG, advance_frames, assistant_item, click_debug, init_chat_ui_test,
    make_png, tool_item, turn_status_item, user_item, wait_until,
};

#[gpui::test]
async fn lightbox_open_source_file_button_and_controls_hint_render_and_emit(
    cx: &mut TestAppContext,
) {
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

    assert!(
        wait_until(visual_cx, 40, 10, |visual_cx| {
            lightbox.read_with(visual_cx, |lb, _| lb.is_ready())
        })
        .await,
        "lightbox must decode local image"
    );
    assert!(
        visual_cx.debug_bounds("lightbox-controls-hint").is_some(),
        "lightbox must render bottom keyboard hint bar"
    );

    click_debug(visual_cx, "lightbox-open-file");
    click_debug(visual_cx, "lightbox-reveal-file");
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

    wait_until(visual_cx, 40, 10, |visual_cx| {
        lightbox.read_with(visual_cx, |lb, _| lb.is_ready())
    })
    .await;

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
    let mut h = ChatViewHarness::mount(cx, "chat-read-local-img", "NiuMaDev");
    h.visual_cx.update(|_window, cx| clear_image_cache(cx));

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

    h.subscribe(move |event| {
        if let ChatViewEvent::OpenImageLightbox(req) = event {
            lightbox_sink.lock().push(req.clone());
        }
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
            input_summary: None,
            local_image_paths: None,
            mcp_target: None,
            is_internal_progress: false,
            focus_label: None,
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
            input_summary: None,
            local_image_paths: None,
            mcp_target: None,
            is_internal_progress: false,
            focus_label: None,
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
            input_summary: None,
            local_image_paths: None,
            mcp_target: None,
            is_internal_progress: false,
            focus_label: None,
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
            input_summary: None,
            local_image_paths: None,
            mcp_target: None,
            is_internal_progress: false,
            focus_label: None,
            created_at_ms: 1_800,
        })),
        assistant_item("a1", 1, "Reviewed.", false, 2_000),
        turn_status_item("s1", 1, TurnOutcome::Completed, 2_100),
    ];

    h.update(|pane, _| {
        pane.set_image_loader(loader);
        pane.set_workspace_root(Some(SharedString::from("/repo")));
    });

    h.apply_items(items, ChatPhase::Ready);

    let (work_key, sg_ids, read_ids, gen_ids, blob_step_has_local) = h.read(|pane| {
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

    h.update(|pane, cx| {
        pane.toggle_work_group(work_key, cx);

        for sg in sg_ids {
            pane.toggle_semantic_group(sg, cx);
        }

        for step_id in &gen_ids {
            pane.toggle_tool_step(step_id.clone(), cx);
        }
    });

    h.visual_cx.run_until_parked();
    h.advance_frames(20, 40);

    assert_eq!(read_ids[0].as_ref(), "work-1-t-read-tool-t-read-read-0");
    assert_eq!(read_ids[1].as_ref(), "work-1-t-read-tool-t-read-read-1");
    assert_eq!(
        read_ids[2].as_ref(),
        "work-1-t-read-tool-t-read-failed-read-0"
    );
    assert_eq!(gen_ids[0].as_ref(), "work-1-t-read-tool-t-view-img");
    assert!(
        h.bounds("work-1-t-read-tool-t-read-read-1-local-img-0")
            .is_none(),
        "non-image Read file must not render image thumbnail"
    );
    assert!(
        h.bounds("work-1-t-read-tool-t-read-failed-read-0-local-img-0")
            .is_none(),
        "failed Read image must not render image thumbnail"
    );

    h.click("work-1-t-read-tool-t-read-read-0-local-img-0");
    h.click("work-1-t-read-tool-t-view-img-gen-img-0");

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
    let mut h = ChatViewHarness::mount(cx, "chat-link-preview-image", "NiuMaDev");

    let lightbox_requests = Arc::new(Mutex::new(Vec::<ImageLightboxRequest>::new()));
    let lightbox_sink = Arc::clone(&lightbox_requests);

    h.subscribe(move |event| {
        if let ChatViewEvent::OpenImageLightbox(req) = event {
            lightbox_sink.lock().push(req.clone());
        }
    });

    let markdown = "Check [Diagram](./docs/arch.png), [Source](src/main.rs), and [Remote](https://example.com/pic.png).";

    h.update(|pane, _| {
        pane.set_workspace_root(Some(SharedString::from("/repo")));
    });

    h.apply_items(
        vec![
            user_item("u1", 1, "Show links", 1_000),
            assistant_item("a1", 1, markdown, false, 1_500),
        ],
        ChatPhase::Ready,
    );

    let img_link_bounds = h
        .read(|pane| pane.link_bounds("./docs/arch.png"))
        .expect("local image link bounds");
    h.visual_cx
        .simulate_click(img_link_bounds.center(), Modifiers::none());
    h.visual_cx.run_until_parked();
    assert!(h.bounds("transcript-link-menu").is_some());
    h.click("link-menu-preview-image");
    assert!(
        h.bounds("transcript-link-menu").is_none(),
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
    let code_link_bounds = h
        .read(|pane| pane.link_bounds("src/main.rs"))
        .expect("code file link bounds");
    h.visual_cx
        .simulate_click(code_link_bounds.center(), Modifiers::none());
    h.visual_cx.run_until_parked();
    assert!(h.bounds("transcript-link-menu").is_some());
    assert!(
        h.bounds("link-menu-preview-image").is_none(),
        "non-image file link must hide Preview image item"
    );

    h.visual_cx.simulate_keystrokes("escape");
    h.visual_cx.run_until_parked();
    assert!(h.bounds("transcript-link-menu").is_none());

    // External URL links ending with an image extension must not expose local Preview image.
    let ext_link_bounds = h
        .read(|pane| pane.link_bounds("https://example.com/pic.png"))
        .expect("external image URL link bounds");
    h.visual_cx
        .simulate_click(ext_link_bounds.center(), Modifiers::none());
    h.visual_cx.run_until_parked();
    assert!(h.bounds("transcript-link-menu").is_some());
    assert!(
        h.bounds("link-menu-preview-image").is_none(),
        "external URL link must hide local Preview image item"
    );
}

#[gpui::test]
async fn right_clicking_transcript_links_opens_and_switches_link_menu(cx: &mut TestAppContext) {
    let mut h = ChatViewHarness::mount(cx, "chat-right-click-links", "NiuMaDev");

    let markdown = "Inspect plain text here.\n\nOpen [Diagram](./docs/arch.png) or visit [Zed](https://zed.dev).";

    h.update(|pane, _| {
        pane.set_workspace_root(Some(SharedString::from("/repo")));
    });

    h.apply_items(
        vec![
            user_item("u1", 1, "Show links", 1_000),
            assistant_item("a1", 1, markdown, false, 1_500),
        ],
        ChatPhase::Ready,
    );

    let local_link_bounds = h
        .read(|pane| pane.link_bounds("./docs/arch.png"))
        .expect("local link bounds");
    let ext_link_bounds = h
        .read(|pane| pane.link_bounds("https://zed.dev"))
        .expect("external link bounds");

    // 1. Right-click local image link opens LinkMenu with local actions.
    h.visual_cx.simulate_mouse_down(
        local_link_bounds.center(),
        MouseButton::Right,
        Modifiers::none(),
    );

    h.visual_cx.simulate_mouse_up(
        local_link_bounds.center(),
        MouseButton::Right,
        Modifiers::none(),
    );

    h.visual_cx.run_until_parked();
    assert!(h.bounds("transcript-link-menu").is_some());
    assert!(h.bounds("link-menu-open-file").is_some());
    assert!(h.bounds("link-menu-preview-image").is_some());

    // 2. Right-clicking a second link while the first menu is open switches directly to it.
    h.visual_cx.simulate_mouse_down(
        ext_link_bounds.center(),
        MouseButton::Right,
        Modifiers::none(),
    );

    h.visual_cx.simulate_mouse_up(
        ext_link_bounds.center(),
        MouseButton::Right,
        Modifiers::none(),
    );

    h.visual_cx.run_until_parked();
    assert!(h.bounds("transcript-link-menu").is_some());
    assert!(h.bounds("link-menu-open-external").is_some());
    assert!(h.bounds("link-menu-copy-url").is_some());

    // 3. Right-clicking outside links dismisses the open LinkMenu.
    let empty_pos = point(px(12.0), px(12.0));
    h.visual_cx
        .simulate_mouse_down(empty_pos, MouseButton::Right, Modifiers::none());
    h.visual_cx
        .simulate_mouse_up(empty_pos, MouseButton::Right, Modifiers::none());
    h.visual_cx.run_until_parked();
    assert!(h.bounds("transcript-link-menu").is_none());

    // 4. Right-clicking an active text selection keeps the selection, hides the horizontal
    // floating bar, and opens the vertical selection context menu at the cursor.
    let copied_events = Arc::new(Mutex::new(Vec::<String>::new()));
    let copied_sink = Arc::clone(&copied_events);

    h.subscribe(move |event| {
        if let ChatViewEvent::CopyText(text) = event {
            copied_sink.lock().push(text.to_string());
        }
    });

    let plain_bounds = h
        .read(|pane| pane.segment_bounds(1, 0))
        .expect("plain text bounds");
    let drag_start = point(plain_bounds.left() + px(4.0), plain_bounds.center().y);
    let drag_end = point(plain_bounds.right() - px(4.0), plain_bounds.center().y);
    h.visual_cx
        .simulate_mouse_down(drag_start, MouseButton::Left, Modifiers::none());
    h.visual_cx
        .simulate_mouse_move(drag_end, Some(MouseButton::Left), Modifiers::none());
    h.visual_cx
        .simulate_mouse_up(drag_end, MouseButton::Left, Modifiers::none());
    h.visual_cx.run_until_parked();

    assert!(h.bounds("transcript-selection-menu").is_some());
    assert!(h.bounds("transcript-selection-context-menu").is_none());

    let selected_before = h.read(|pane| pane.selected_text());
    assert!(!selected_before.trim().is_empty());

    let selected_pos = point(plain_bounds.left() + px(36.0), plain_bounds.center().y);
    h.visual_cx
        .simulate_mouse_down(selected_pos, MouseButton::Right, Modifiers::none());
    h.visual_cx
        .simulate_mouse_up(selected_pos, MouseButton::Right, Modifiers::none());
    h.visual_cx.run_until_parked();

    assert_eq!(h.read(|pane| pane.selected_text()), selected_before);
    assert!(
        h.bounds("transcript-selection-menu").is_none(),
        "horizontal floating toolbar must hide while right-click selection context menu is open"
    );
    assert!(h.bounds("transcript-selection-context-menu").is_some());
    assert!(h.bounds("selection-context-copy").is_some());
    assert!(h.bounds("selection-context-quote").is_some());

    // 5. Right-clicking a second spot inside the same selection keeps the context menu open.
    let second_pos = point(plain_bounds.left() + px(16.0), plain_bounds.center().y);
    h.visual_cx
        .simulate_mouse_down(second_pos, MouseButton::Right, Modifiers::none());
    h.visual_cx
        .simulate_mouse_up(second_pos, MouseButton::Right, Modifiers::none());
    h.visual_cx.run_until_parked();

    assert!(h.bounds("transcript-selection-context-menu").is_some());

    // 6. Clicking Copy in the selection context menu emits CopyText and dismisses the menu.
    h.click("selection-context-copy");

    assert!(h.bounds("transcript-selection-context-menu").is_none());
    assert_eq!(copied_events.lock().as_slice(), &[selected_before]);

    // 7. Right-clicking unselected plain text opens neither LinkMenu nor selection ContextMenu.
    h.visual_cx
        .simulate_mouse_down(empty_pos, MouseButton::Left, Modifiers::none());
    h.visual_cx
        .simulate_mouse_up(empty_pos, MouseButton::Left, Modifiers::none());
    h.visual_cx.run_until_parked();

    h.visual_cx
        .simulate_mouse_down(selected_pos, MouseButton::Right, Modifiers::none());
    h.visual_cx
        .simulate_mouse_up(selected_pos, MouseButton::Right, Modifiers::none());
    h.visual_cx.run_until_parked();
    assert!(h.bounds("transcript-link-menu").is_none());
    assert!(h.bounds("transcript-selection-context-menu").is_none());
}

#[gpui::test]
fn work_group_keeps_viewed_images_visible_when_expanded(cx: &mut TestAppContext) {
    let mut h = ChatViewHarness::mount(cx, "chat-viewed-work-images", "NiuMaDev");
    h.visual_cx.update(|_window, cx| clear_image_cache(cx));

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

    h.subscribe(move |event| {
        if let ChatViewEvent::OpenImageLightbox(req) = event {
            lightbox_sink.lock().push(req.clone());
        }
    });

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

    h.update(|pane, _| {
        pane.set_workspace_root(Some(SharedString::from("/repo")));
        pane.set_image_loader(loader);
    });

    h.apply_items(
        vec![
            user_item("u1", 1, "Inspect screenshots", 1_750_000_000_000),
            read_first,
            view_second,
            failed_read,
        ],
        ChatPhase::Idle,
    );

    h.advance_frames(1, 0);

    let work_key = h.read(|pane| {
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

    let strip_sel = format!("work-group-viewed-images:{work_key}");
    let tile1_sel = format!("{work_key}-viewed-1");
    assert!(
        h.bounds(&strip_sel).is_some(),
        "collapsed work group must display viewed-images strip"
    );

    h.click(&tile1_sel);
    let requests = lightbox_requests.lock().clone();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].images.len(), 2);
    assert_eq!(requests[0].initial_index, 1);

    // Expanding the WorkGroup must keep the viewed-images strip visible below the expanded tree.
    h.update(|pane, cx| {
        pane.toggle_work_group(work_key.clone(), cx);
    });
    h.visual_cx.run_until_parked();
    h.advance_frames(1, 0);

    let reveal_bounds = h
        .bounds(&format!("work-group-reveal:{work_key}"))
        .expect("expanded work group tree must be mounted");
    let expanded_strip_bounds = h
        .bounds(&strip_sel)
        .expect("expanding work group must keep viewed-images strip visible");
    assert!(
        reveal_bounds.bottom() <= expanded_strip_bounds.top(),
        "viewed-images strip must sit below the expanded step tree"
    );

    // Collapsing again keeps the strip visible.
    h.update(|pane, cx| {
        pane.toggle_work_group(work_key, cx);
    });
    h.visual_cx.run_until_parked();
    h.advance_frames(1, 0);
    assert!(
        h.bounds(&strip_sel).is_some(),
        "collapsing work group again must keep viewed-images strip visible"
    );
    h.visual_cx.update(|_window, cx| clear_image_cache(cx));
}

#[gpui::test]
fn markdown_gallery_non_image_file_chip_and_external_click_to_load(cx: &mut TestAppContext) {
    let mut h = ChatViewHarness::mount(cx, "chat-md-gallery-and-external", "NiuMaDev");
    h.visual_cx.update(|_window, cx| clear_image_cache(cx));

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

    h.subscribe(move |event| match event {
        ChatViewEvent::OpenImageLightbox(req) => lightbox_sink.lock().push(req.clone()),
        ChatViewEvent::OpenFile(path) => files_sink.lock().push(path.clone()),
        _ => {}
    });

    let markdown = concat!(
        "![One](./a.png)\n\n",
        "<img src=\"./b.png\" alt=\"Two\" width=\"240\" height=\"120\">\n\n",
        "![Config](./Cargo.toml)\n\n",
        "![Remote](https://example.com/pic.png)"
    );

    h.update(|pane, _| {
        pane.set_workspace_root(Some(SharedString::from("/repo")));
        pane.set_image_loader(loader);
    });

    h.apply_items(
        vec![
            user_item("u1", 1, "Show assets", 1_750_000_000_000),
            assistant_item("a1", 1, markdown, false, 1_750_000_001_000),
        ],
        ChatPhase::Idle,
    );

    h.advance_frames(1, 0);

    let row_key = h.read(|pane| {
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
    h.click(&format!("{row_key}-img-file-2"));
    assert_eq!(
        opened_files.lock().as_slice(),
        &[SharedString::from("/repo/Cargo.toml")]
    );

    // Clicking the second HTML image (block idx 1) opens the unified 2-image message gallery at index 1.
    let img2_sel = format!("{row_key}-md-img-1-inline-img-0");
    let img2_bounds = h
        .bounds(&img2_sel)
        .expect("HTML img with authored width/height must render");
    assert!((f32::from(img2_bounds.size.width) - 240.0).abs() <= 2.0);
    assert!((f32::from(img2_bounds.size.height) - 120.0).abs() <= 2.0);
    h.click(&img2_sel);

    {
        let reqs = lightbox_requests.lock();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].images.len(), 2);
        assert_eq!(reqs[0].initial_index, 1);
    }

    // Clicking "Load image" on external image card (block idx 3) loads it inline via RemoteUrl.
    h.click(&format!("{row_key}-ext-img-load-3"));
    h.advance_frames(1, 0);

    assert!(
        loaded_sources.lock().iter().any(|src| matches!(
            src,
            ImageSourceRef::RemoteUrl { url } if url.as_ref() == "https://example.com/pic.png"
        )),
        "clicking Load image must fetch RemoteUrl"
    );

    h.click(&format!("{row_key}-md-img-3-inline-img-0"));
    let reqs = lightbox_requests.lock();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[1].images.len(), 3);
    assert_eq!(reqs[1].initial_index, 2);
    h.visual_cx.update(|_window, cx| clear_image_cache(cx));
}

#[gpui::test]
fn local_image_rewrite_revalidates_without_flicker_or_spurious_redraw(cx: &mut TestAppContext) {
    let mut h = ChatViewHarness::mount(cx, "chat-local-rewrite-refresh", "NiuMaDev");
    h.visual_cx.update(|_window, cx| clear_image_cache(cx));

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

    h.update(|pane, _| {
        pane.set_workspace_root(Some(SharedString::from("/repo")));
        pane.set_image_loader(loader);
    });

    h.apply_items(
        vec![
            user_item("u1", 1, "Generate chart", 1_750_000_000_000),
            assistant_item("a1", 1, "![Chart](./chart.png)", false, 1_750_000_001_000),
        ],
        ChatPhase::Idle,
    );

    h.advance_frames(1, 0);

    let row_key = h.read(|pane| {
        pane.rows()
            .iter()
            .find_map(|row| match row.as_ref() {
                PreparedRow::AssistantMarkdown(md) => Some(md.key.clone()),
                _ => None,
            })
            .expect("assistant row")
    });

    let img_sel = format!("{row_key}-md-img-0-inline-img-0");
    let bounds_v1 = h.bounds(&img_sel).expect("v1 chart bounds");
    assert!((f32::from(bounds_v1.size.width) - 120.0).abs() <= 2.0);
    assert!((f32::from(bounds_v1.size.height) - 120.0).abs() <= 2.0);

    // Advance epoch WITHOUT changing file stamp -> background revalidation must NOT trigger a redraw.
    h.update(|pane, cx| {
        pane.bump_local_media_epoch();
        cx.notify();
    });
    h.visual_cx
        .update(|window, cx| window.simulate_next_frame(cx));
    let renders_after_trigger = h.read(|pane| pane.render_count());
    h.visual_cx.run_until_parked();
    h.visual_cx
        .update(|window, cx| window.simulate_next_frame(cx));

    assert_eq!(
        h.read(|pane| pane.render_count()),
        renders_after_trigger,
        "unchanged local image revalidation must not emit a spurious cx.notify()"
    );

    // Rewrite image on disk (v2: 240x120) and advance epoch via completed Execute tool patch.
    version.store(2, Ordering::Release);

    h.apply_ops(vec![ViewOp::SpliceItems {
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
    }]);

    h.advance_frames(1, 0);
    let bounds_v2 = h.bounds(&img_sel).expect("v2 chart bounds");

    assert!(
        (f32::from(bounds_v2.size.width) - 240.0).abs() <= 2.0,
        "rewritten local image must refresh to updated dimensions (got {:?})",
        bounds_v2.size
    );
    assert!((f32::from(bounds_v2.size.height) - 120.0).abs() <= 2.0);
    h.visual_cx.update(|_window, cx| clear_image_cache(cx));
}

#[gpui::test]
fn inline_image_context_menu_actions_and_escape_dismiss(cx: &mut TestAppContext) {
    let mut h = ChatViewHarness::mount(cx, "chat-image-context-menu", "NiuMaDev");
    h.visual_cx.update(|_window, cx| clear_image_cache(cx));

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

    h.subscribe(move |event| match event {
        ChatViewEvent::OpenImageLightbox(req) => lightbox_sink.lock().push(req.clone()),
        ChatViewEvent::CopyText(text) => copy_sink.lock().push(text.clone()),
        ChatViewEvent::OpenFile(path) => open_file_sink.lock().push(path.clone()),
        ChatViewEvent::RevealFile(path) => reveal_file_sink.lock().push(path.clone()),
        ChatViewEvent::OpenUrl(url) => open_url_sink.lock().push(url.clone()),
        ChatViewEvent::ImageActionNotice(notice) => notice_sink.lock().push(notice.clone()),
        _ => {}
    });

    let markdown = "![Diagram](./docs/diagram.png)\n\n![Remote](https://example.com/remote.png)";

    h.update(|pane, cx| {
        pane.set_workspace_root(Some(SharedString::from("/repo")));
        pane.set_image_loader(loader);
        pane.set_auto_load_external_images(true, cx);
    });

    h.apply_items(
        vec![
            user_item("u1", 1, "Inspect images", 1_750_000_000_000),
            assistant_item("a1", 1, markdown, false, 1_750_000_001_000),
        ],
        ChatPhase::Idle,
    );

    h.advance_frames(1, 0);

    let row_key = h.read(|pane| {
        pane.rows()
            .iter()
            .find_map(|row| match row.as_ref() {
                PreparedRow::AssistantMarkdown(md) => Some(md.key.clone()),
                _ => None,
            })
            .expect("assistant row")
    });

    let local_bounds = h
        .bounds(&format!("{row_key}-md-img-0-inline-img-0"))
        .expect("local inline image bounds");
    let remote_bounds = h
        .bounds(&format!("{row_key}-md-img-1-inline-img-0"))
        .expect("remote inline image bounds");

    let right_click = |visual_cx: &mut VisualTestContext, pos| {
        visual_cx.simulate_mouse_down(pos, MouseButton::Right, Modifiers::none());
        visual_cx.run_until_parked();
        visual_cx.simulate_mouse_up(pos, MouseButton::Right, Modifiers::none());
        visual_cx.run_until_parked();
    };

    // 1. Right-click local image -> local menu items shown, URL items hidden.
    right_click(h.visual_cx, local_bounds.center());

    assert!(h.bounds("transcript-image-context-menu").is_some());
    assert!(h.bounds("image-context-view").is_some());
    assert!(h.bounds("image-context-copy").is_some());
    assert!(h.bounds("image-context-save").is_some());
    assert!(h.bounds("image-context-copy-path").is_some());
    assert!(h.bounds("image-context-copy-relative-path").is_some());
    assert!(h.bounds("image-context-open-file").is_some());
    assert!(h.bounds("image-context-reveal-file").is_some());
    assert!(h.bounds("image-context-copy-url").is_none());
    assert!(h.bounds("image-context-open-url").is_none());

    // View image opens the unified 2-image Lightbox at index 0 and dismisses menu.
    h.click("image-context-view");

    assert!(h.bounds("transcript-image-context-menu").is_none());
    assert_eq!(lightbox_requests.lock().len(), 1);
    assert_eq!(lightbox_requests.lock()[0].images.len(), 2);
    assert_eq!(lightbox_requests.lock()[0].initial_index, 0);

    // 2. Copy relative path, copy full path, open file, reveal file.
    right_click(h.visual_cx, local_bounds.center());
    h.click("image-context-copy-relative-path");

    right_click(h.visual_cx, local_bounds.center());
    h.click("image-context-copy-path");

    right_click(h.visual_cx, local_bounds.center());
    h.click("image-context-open-file");

    right_click(h.visual_cx, local_bounds.center());
    h.click("image-context-reveal-file");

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
    right_click(h.visual_cx, local_bounds.center());
    h.click("image-context-copy");

    assert!(
        image_notices
            .lock()
            .iter()
            .any(|notice| matches!(notice, ImageActionNotice::Copied)),
        "copy image must emit Copied notice"
    );
    assert!(
        h.visual_cx.read_from_clipboard().is_some(),
        "copy image must populate clipboard"
    );

    // 4. Save image prompts for a new path, writes bytes, and emits Saved notice.
    let save_dir = env::temp_dir().join(format!("nmd-image-ctx-save-test-{}", process::id()));

    let _ = fs::remove_dir_all(&save_dir);
    fs::create_dir_all(&save_dir).expect("create temp save dir");
    let target_file = save_dir.join("saved-diagram.png");
    let target_for_prompt = target_file.clone();
    right_click(h.visual_cx, local_bounds.center());
    h.click("image-context-save");
    assert!(
        h.visual_cx.did_prompt_for_new_path(),
        "Save image must invoke native save dialog"
    );

    h.visual_cx
        .simulate_new_path_selection(move |_dir| Some(target_for_prompt));
    h.visual_cx.run_until_parked();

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
    right_click(h.visual_cx, remote_bounds.center());
    assert!(h.bounds("image-context-copy-url").is_some());
    assert!(h.bounds("image-context-open-url").is_some());
    assert!(h.bounds("image-context-open-file").is_none());
    h.click("image-context-open-url");
    assert_eq!(
        opened_urls.lock().as_slice(),
        &[SharedString::from("https://example.com/remote.png")]
    );

    // 6. Escape dismisses an open image context menu.
    right_click(h.visual_cx, remote_bounds.center());
    assert!(h.bounds("transcript-image-context-menu").is_some());

    h.visual_cx.simulate_keystrokes("escape");
    h.visual_cx.run_until_parked();

    assert!(
        h.bounds("transcript-image-context-menu").is_none(),
        "Escape must close open image context menu"
    );

    h.visual_cx.update(|_window, cx| clear_image_cache(cx));
}

#[gpui::test]
fn user_bubble_standalone_media_and_collage_layout(cx: &mut TestAppContext) {
    fn make_blob(id: &str, len: u64) -> BlobRef {
        BlobRef {
            blob_id: BlobId::from(id),
            media_type: "image/png".to_string(),
            byte_length: len,
        }
    }

    let mut h = ChatViewHarness::mount(cx, "chat-user-collage", "NiuMaDev");
    h.visual_cx.update(|_window, cx| clear_image_cache(cx));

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

    h.subscribe(move |event| {
        if let ChatViewEvent::OpenImageLightbox(req) = event {
            lightbox_sink.lock().push(req.clone());
        }
    });

    let png_len = wide_png.len() as u64;

    let single_image_user = TranscriptItem::UserMessage(Box::new(UserMessageItem {
        id: "u-single".into(),
        turn: 1,
        text: String::new(),
        attachments: vec![make_blob("blob-single", png_len)],
        references: None,
        async_question_replies: None,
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
        async_question_replies: None,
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
        async_question_replies: None,
        created_at_ms: 1_750_000_002_000,
    }));

    h.update(|pane, _| {
        pane.set_image_loader(loader);
    });

    h.apply_items(
        vec![single_image_user, mixed_three_user, five_image_user],
        ChatPhase::Idle,
    );
    h.advance_frames(1, 0);

    // 1. Pure single image: media frame exists, text bubble shell is omitted, 2:1 ratio -> 320x160.
    let single_media = h
        .bounds("user-media:user-u-single")
        .expect("single-image user media block must render");

    assert!(
        h.bounds("user-bubble:user-u-single").is_none(),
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
    let single_tile = h
        .bounds("user-u-single-att-img-0")
        .expect("single user attachment tile");
    h.visual_cx
        .simulate_mouse_down(single_tile.center(), MouseButton::Right, Modifiers::none());
    h.visual_cx.run_until_parked();
    h.visual_cx
        .simulate_mouse_up(single_tile.center(), MouseButton::Right, Modifiers::none());
    h.visual_cx.run_until_parked();

    assert!(
        h.bounds("transcript-image-context-menu").is_some(),
        "right-clicking user attachment must open image context menu"
    );

    h.visual_cx.simulate_keystrokes("escape");
    h.visual_cx.run_until_parked();

    // 2. Mixed 3-image message: media collage sits above text bubble; hero left + 2 stacked right.
    let collage_media = h
        .bounds("user-media:user-u-collage")
        .expect("3-image collage media frame");
    let collage_bubble = h
        .bounds("user-bubble:user-u-collage")
        .expect("mixed user text bubble");
    assert!(
        collage_media.bottom() <= collage_bubble.top(),
        "media collage must sit above the text bubble"
    );

    let tile0 = h
        .bounds("user-u-collage-att-img-0")
        .expect("collage hero tile");
    let tile1 = h
        .bounds("user-u-collage-att-img-1")
        .expect("collage top-right tile");
    let tile2 = h
        .bounds("user-u-collage-att-img-2")
        .expect("collage bottom-right tile");
    assert!(tile0.right() <= tile1.left());
    assert!(tile1.bottom() <= tile2.top());
    assert!(f32::from(tile0.size.height) > f32::from(tile1.size.height) * 1.5);

    h.click("user-u-collage-att-img-2");

    assert_eq!(lightbox_requests.lock().len(), 1);
    assert_eq!(lightbox_requests.lock()[0].images.len(), 3);
    assert_eq!(lightbox_requests.lock()[0].initial_index, 2);

    // 3. Odd 5-image collage: final lone tile spans full collage width.
    let five_pair_left = h
        .bounds("user-u-five-att-img-0")
        .expect("5-image pair tile 0");
    let five_lone = h
        .bounds("user-u-five-att-img-4")
        .expect("5-image final lone tile");

    assert!(
        f32::from(five_lone.size.width) > f32::from(five_pair_left.size.width) * 1.8,
        "odd final collage tile should span full width (lone={:?}, pair={:?})",
        five_lone.size,
        five_pair_left.size
    );

    h.visual_cx.update(|_window, cx| clear_image_cache(cx));
}

#[gpui::test]
fn failed_remote_inline_image_offers_open_in_browser_fallback(cx: &mut TestAppContext) {
    let mut h = ChatViewHarness::mount(cx, "chat-failed-remote-fallback", "NiuMaDev");
    h.visual_cx.update(|_window, cx| clear_image_cache(cx));

    let loader: ImageByteLoader = Arc::new(|_source| Err("HTTP 403 Forbidden".to_string()));
    let opened_urls = Arc::new(Mutex::new(Vec::<SharedString>::new()));
    let url_sink = Arc::clone(&opened_urls);

    h.subscribe(move |event| {
        if let ChatViewEvent::OpenUrl(url) = event {
            url_sink.lock().push(url.clone());
        }
    });

    h.update(|pane, cx| {
        pane.set_image_loader(loader);
        pane.set_auto_load_external_images(true, cx);
    });

    h.apply_items(
        vec![
            user_item("u1", 1, "Load remote", 1_750_000_000_000),
            assistant_item(
                "a1",
                1,
                "![Blocked](https://example.com/blocked.png)",
                false,
                1_750_000_001_000,
            ),
        ],
        ChatPhase::Idle,
    );

    h.advance_frames(1, 0);

    let row_key = h.read(|pane| {
        pane.rows()
            .iter()
            .find_map(|row| match row.as_ref() {
                PreparedRow::AssistantMarkdown(md) => Some(md.key.clone()),
                _ => None,
            })
            .expect("assistant row")
    });

    h.click(&format!("{row_key}-md-img-0-failed-open-0"));
    assert_eq!(
        opened_urls.lock().as_slice(),
        &[SharedString::from("https://example.com/blocked.png")]
    );
    h.visual_cx.update(|_window, cx| clear_image_cache(cx));
}

#[gpui::test]
fn lightbox_save_image_writes_bytes_and_emits_save_success(cx: &mut TestAppContext) {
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
    advance_frames(visual_cx, 1, 0);

    let save_dir = env::temp_dir().join(format!("nmd-lightbox-save-test-{}", process::id()));

    let _ = fs::remove_dir_all(&save_dir);
    fs::create_dir_all(&save_dir).expect("create temp save dir");
    let target_file = save_dir.join("exported-preview.png");
    let target_for_prompt = target_file.clone();
    click_debug(visual_cx, "lightbox-save-image");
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
