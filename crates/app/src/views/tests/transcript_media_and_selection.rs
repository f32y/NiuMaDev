use std::fs;
use std::time::Duration;

use gpui::{Modifiers, MouseButton, TestAppContext, point, px};
use nmd_base::id::{ExternalChatId, ProviderId, TranscriptItemId};
use nmd_chat::agent_client::{
    BoxFuture, ClientEvent, PromptOutcome, PromptStopReason, PromptSubmission,
};
use nmd_chat::error::ChatError;
use nmd_chat::test_support::{TestAgentClient, simple_client_factory};
use nmd_chat_ui::{PreparedRow, clear_mermaid_cache};
use nmd_protocol::chat::{
    AssistantMessageItem, ChatPhase, ChatSnapshot, TranscriptItem, UserMessageItem, ViewCursor,
    ViewSlots,
};
use tempfile::TempDir;
use tokio::sync::mpsc;

use super::super::test_support::{
    click_debug, click_debug_no_park, init_test_app, mount_main_view, mount_main_view_raw,
    pump_until, wait_for_runtime, wait_until,
};
use super::helpers::TINY_PNG;
use crate::app_runtime::AppRuntime;

#[gpui::test]
async fn transcript_cross_block_selection_menus_quote_copy_and_links_roundtrip(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let workspace_dir = temp_dir.path().join("sel-repo");
    fs::create_dir_all(workspace_dir.join("src")).expect("create workspace src dir");
    fs::write(workspace_dir.join("src/main.rs"), "fn main() {}\n").expect("write main.rs");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");
    init_test_app(cx);
    let (view, visual_cx) = mount_main_view(bridge, cx);

    let store = view.read_with(visual_cx, |main_view, _| main_view.state().clone());

    let chat = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                workspace_dir.to_string_lossy().to_string(),
                Some("SelRepo".to_string()),
                cx,
            )
            .expect("add workspace");

        store
            .create_chat(Some(ws.id), None, Some("Selection Chat".to_string()), cx)
            .expect("create chat")
    });

    visual_cx.run_until_parked();

    let (chat_view, composer_view) = view.read_with(visual_cx, |v, cx| {
        let ws = v.workspace_view().read(cx);
        (
            ws.active_chat_view().expect("active chat view"),
            ws.composer_view().clone(),
        )
    });

    let md = concat!(
        "Intro paragraph with [src/main.rs](src/main.rs) and [Zed](https://zed.dev).\n\n",
        "```rust\nfn main() {\n    println!(\"hello\");\n}\n```\n\n",
        "Closing paragraph text.\n\n",
        "src/main.rs\n\n",
        "https://zed.dev/docs"
    );

    chat_view.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat.chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 2,
                    total_items: 2,
                },
                items: vec![
                    TranscriptItem::UserMessage(Box::new(UserMessageItem {
                        id: TranscriptItemId::from("u-sel-1"),
                        turn: 1,
                        text: "Review the code".to_string(),
                        attachments: Vec::new(),
                        references: None,
                        created_at_ms: 1000,
                    })),
                    TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
                        id: TranscriptItemId::from("a-sel-1"),
                        turn: 1,
                        text: md.to_string(),
                        streaming: false,
                        images: None,
                        async_questions: None,
                        created_at_ms: 1500,
                    })),
                ],
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    title: "Selection Chat".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    // 1. Drag across paragraph 0 -> code block 1 -> paragraph 2 inside row 1.
    let p0_bounds = chat_view
        .read_with(visual_cx, |pane, _| pane.segment_bounds(1, 0))
        .expect("paragraph 0 bounds");
    let p2_bounds = chat_view
        .read_with(visual_cx, |pane, _| pane.segment_bounds(1, 2))
        .expect("paragraph 2 bounds");
    let drag_start = point(p0_bounds.left() + px(4.0), p0_bounds.center().y);
    let drag_end = point(p2_bounds.right() - px(4.0), p2_bounds.center().y);
    visual_cx.simulate_mouse_down(drag_start, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_move(drag_end, Some(MouseButton::Left), Modifiers::none());
    visual_cx.simulate_mouse_up(drag_end, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    let cross_text = chat_view.read_with(visual_cx, |pane, _| pane.selected_text());

    assert!(
        cross_text.contains("Intro paragraph")
            && cross_text.contains("fn main()")
            && cross_text.contains("Closing"),
        "cross-block selection must span paragraph, code block, and closing paragraph: got {cross_text:?}"
    );
    assert!(
        visual_cx
            .debug_bounds("transcript-selection-menu")
            .is_some(),
        "SelectionMenu must open on mouse up"
    );
    assert!(visual_cx.debug_bounds("selection-menu-copy").is_some());
    assert!(visual_cx.debug_bounds("selection-menu-quote").is_some());
    assert!(visual_cx.debug_bounds("selection-menu-open-file").is_none());

    // Keyboard Cmd+C / Ctrl+C copies selection directly to clipboard.
    let copy_stroke = if cfg!(target_os = "macos") {
        "cmd-c"
    } else {
        "ctrl-c"
    };

    visual_cx.simulate_keystrokes(copy_stroke);
    visual_cx.run_until_parked();
    let clip_text = visual_cx
        .read_from_clipboard()
        .and_then(|item| item.text())
        .expect("clipboard must contain copied selection");
    assert_eq!(clip_text, cross_text);

    // Drag again and click Quote -> inserts formatted blockquote into Composer.
    visual_cx.simulate_mouse_down(drag_start, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_move(drag_end, Some(MouseButton::Left), Modifiers::none());
    visual_cx.simulate_mouse_up(drag_end, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();
    click_debug(visual_cx, "selection-menu-quote");

    let draft_after_quote = composer_view.read_with(visual_cx, |c, cx| c.draft_text(cx));
    assert!(
        draft_after_quote.starts_with("> ") && draft_after_quote.contains("fn main()"),
        "Quote must insert Markdown blockquote into Composer: got {draft_after_quote:?}"
    );
    assert!(
        visual_cx
            .debug_bounds("transcript-selection-menu")
            .is_none(),
        "Quote must dismiss SelectionMenu"
    );

    // 2. Selecting a local file path shows Open File + Add @Ref and adds a workspace reference.
    let path_bounds = chat_view
        .read_with(visual_cx, |pane, _| pane.segment_bounds(1, 3))
        .expect("local path paragraph bounds");
    let path_start = point(path_bounds.left() + px(1.0), path_bounds.center().y);
    let path_end = point(path_bounds.right() - px(1.0), path_bounds.center().y);
    visual_cx.simulate_mouse_down(path_start, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_move(path_end, Some(MouseButton::Left), Modifiers::none());
    visual_cx.simulate_mouse_up(path_end, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds("selection-menu-open-file").is_some(),
        "local file selection must expose Open File"
    );
    click_debug(visual_cx, "selection-menu-add-ref");

    // Poll briefly for background Tokio file resolution to deliver the @Ref chip.
    let _ = pump_until(visual_cx, |vcx| {
        composer_view.read_with(vcx, |c, _| !c.references().is_empty())
    })
    .await;
    let refs = composer_view.read_with(visual_cx, |c, _| c.references().to_vec());
    assert_eq!(refs.len(), 1);
    assert_eq!(refs[0].relative_path, "src/main.rs");

    // 3. Selecting an external URL shows Open Link.
    let url_bounds = chat_view
        .read_with(visual_cx, |pane, _| pane.segment_bounds(1, 4))
        .expect("url paragraph bounds");
    let url_start = point(url_bounds.left() + px(1.0), url_bounds.center().y);
    let url_end = point(url_bounds.right() - px(1.0), url_bounds.center().y);
    visual_cx.simulate_mouse_down(url_start, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_move(url_end, Some(MouseButton::Left), Modifiers::none());
    visual_cx.simulate_mouse_up(url_end, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds("selection-menu-open-link").is_some(),
        "URL selection must expose Open Link"
    );

    // 4. Left-clicking an inline local Markdown link opens LinkMenu with local file actions.
    let local_link_bounds = chat_view
        .read_with(visual_cx, |pane, _| pane.link_bounds("src/main.rs"))
        .expect("local link bounds");
    visual_cx.simulate_click(local_link_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();
    assert!(visual_cx.debug_bounds("transcript-link-menu").is_some());
    assert!(visual_cx.debug_bounds("link-menu-open-file").is_some());
    assert!(visual_cx.debug_bounds("link-menu-reveal").is_some());
    assert!(visual_cx.debug_bounds("link-menu-add-ref").is_some());
    assert!(visual_cx.debug_bounds("link-menu-copy-path").is_some());

    click_debug(visual_cx, "link-menu-copy-relative");
    assert!(visual_cx.debug_bounds("transcript-link-menu").is_none());
    let copied_rel = visual_cx
        .read_from_clipboard()
        .and_then(|item| item.text())
        .expect("clipboard must contain relative path");
    assert_eq!(copied_rel, "src/main.rs");

    // 5. Left-clicking an inline external Markdown link opens external LinkMenu; Escape dismisses.
    let ext_link_bounds = chat_view
        .read_with(visual_cx, |pane, _| pane.link_bounds("https://zed.dev"))
        .expect("external link bounds");
    visual_cx.simulate_click(ext_link_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();
    assert!(visual_cx.debug_bounds("transcript-link-menu").is_some());
    assert!(visual_cx.debug_bounds("link-menu-open-external").is_some());
    assert!(visual_cx.debug_bounds("link-menu-copy-url").is_some());

    visual_cx.simulate_keystrokes("escape");
    visual_cx.run_until_parked();
    assert!(
        visual_cx.debug_bounds("transcript-link-menu").is_none(),
        "Escape must dismiss LinkMenu"
    );
}

#[gpui::test]
async fn transcript_images_render_across_all_four_sources_and_open_lightbox(
    cx: &mut TestAppContext,
) {
    use nmd_base::id::ToolCallId;
    use nmd_chat_ui::clear_image_cache;
    use nmd_protocol::chat::{AssistantMessageItem, ToolCallItem, ToolCallStatus, ToolCallType};

    init_test_app(cx);
    let data_dir = TempDir::new().expect("data dir");
    let project_dir = TempDir::new().expect("project dir");
    fs::write(project_dir.path().join("diagram.png"), TINY_PNG).expect("write diagram.png");
    let bridge = AppRuntime::open_in_memory(data_dir.path()).expect("open runtime");
    let blob_user_1 = bridge
        .store_image_blob(TINY_PNG, "image/png")
        .expect("store user blob 1");

    // Distinct valid 1x1 PNG (slightly different chunk order/bytes via red pixel) for gallery index 2.
    let mut second_png = Vec::new();

    {
        use std::io::Cursor;

        let mut img_buf = image::RgbaImage::new(2, 2);

        for pixel in img_buf.pixels_mut() {
            *pixel = image::Rgba([220, 40, 40, 255]);
        }

        let mut cursor = Cursor::new(&mut second_png);
        image::DynamicImage::ImageRgba8(img_buf)
            .write_to(&mut cursor, image::ImageFormat::Png)
            .expect("encode second png");
    }

    let blob_user_2 = bridge
        .store_image_blob(&second_png, "image/png")
        .expect("store user blob 2");
    let blob_assistant = bridge
        .store_image_blob(&second_png, "image/png")
        .expect("store assistant blob");
    let blob_tool = bridge
        .store_image_blob(TINY_PNG, "image/png")
        .expect("store tool blob");
    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);
    visual_cx.update(|_window, cx| clear_image_cache(cx));
    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws_id = store.update(visual_cx, |s, cx| {
        s.add_workspace(
            project_dir.path().to_string_lossy().to_string(),
            Some("ImageWS".to_string()),
            cx,
        )
        .expect("add workspace")
        .id
    });

    let chat = store.update(visual_cx, |s, cx| {
        s.create_chat(Some(ws_id), Some(ProviderId::from("claude")), None, cx)
            .expect("create chat")
    });
    visual_cx.run_until_parked();

    let chat_view = view.read_with(visual_cx, |v, cx| {
        v.workspace_view()
            .read(cx)
            .active_chat_view()
            .expect("active chat view")
    });

    let snapshot = ChatSnapshot {
        chat_id: chat.chat_id.clone(),
        cursor: ViewCursor {
            revision: 1,
            start_index: 0,
            end_index: 3,
            total_items: 3,
        },
        items: vec![
            TranscriptItem::UserMessage(Box::new(UserMessageItem {
                id: TranscriptItemId::from("u-img"),
                turn: 1,
                text: "Check these screenshots".to_string(),
                attachments: vec![blob_user_1, blob_user_2],
                references: None,
                created_at_ms: 1_700_000_000_000,
            })),
            TranscriptItem::ToolCall(Box::new(ToolCallItem {
                id: TranscriptItemId::from("tc-img"),
                turn: 1,
                tool_call_id: ToolCallId::from("call-shot"),
                name: "screenshot".to_string(),
                title: "Capture screenshot".to_string(),
                tool_type: ToolCallType::Other,
                status: ToolCallStatus::Completed,
                input_text: None,
                output_text: None,
                exit_code: None,
                locations: Vec::new(),
                diffs: None,
                images: Some(vec![blob_tool]),
                html_render: None,
                created_at_ms: 1_700_000_001_000,
            })),
            TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
                id: TranscriptItemId::from("a-img"),
                turn: 1,
                text: "Local preview:\n\n![Local Diagram](./diagram.png)\n\n![External Pic](https://example.com/pic.png)".to_string(),
                images: Some(vec![blob_assistant]),
                async_questions: None,
                streaming: false,
                created_at_ms: 1_700_000_002_000,
            })),
        ],
        slots: ViewSlots {
            phase: ChatPhase::Ready,
            ..ViewSlots::default()
        },
    };

    chat_view.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(snapshot, cx);
    });

    for _ in 0..40 {
        visual_cx.run_until_parked();
        visual_cx
            .background_executor
            .timer(Duration::from_millis(10))
            .await;

        if visual_cx.debug_bounds("user-u-img-att-img-0").is_some()
            && visual_cx
                .debug_bounds("assistant-a-img-resp-inline-img-0")
                .is_some()
        {
            break;
        }
    }

    let user_thumb_bounds = visual_cx
        .debug_bounds("user-u-img-att-img-0")
        .expect("user attachment thumbnail 0 must render");

    assert!(
        visual_cx.debug_bounds("user-u-img-att-img-1").is_some(),
        "second user attachment thumbnail must render"
    );
    assert!(
        visual_cx
            .debug_bounds("assistant-a-img-resp-inline-img-0")
            .is_some(),
        "assistant response image must render"
    );
    assert!(
        visual_cx
            .debug_bounds("assistant-a-img-md-img-1-inline-img-0")
            .is_some(),
        "markdown local image must render"
    );
    assert!(
        visual_cx
            .debug_bounds("assistant-a-img-ext-img-2")
            .is_some(),
        "markdown external image must render as safe link card"
    );

    // Click first user thumbnail to open multi-image lightbox.
    visual_cx.simulate_mouse_down(
        user_thumb_bounds.center(),
        MouseButton::Left,
        Modifiers::none(),
    );

    visual_cx.simulate_mouse_up(
        user_thumb_bounds.center(),
        MouseButton::Left,
        Modifiers::none(),
    );

    let lightbox = view.read_with(visual_cx, |v, _| v.image_lightbox().clone());
    wait_until(visual_cx, 60, 10, |visual_cx| {
        lightbox.read_with(visual_cx, |lb, _| lb.is_ready())
    })
    .await;

    assert!(
        visual_cx.debug_bounds("image-lightbox-dialog").is_some(),
        "lightbox modal must open on thumbnail click"
    );
    assert!(
        visual_cx.debug_bounds("lightbox-counter").is_some(),
        "multi-image gallery must show counter"
    );
    assert!(
        visual_cx.debug_bounds("lightbox-open-file").is_some(),
        "lightbox header must show open source file button"
    );
    assert!(
        visual_cx.debug_bounds("lightbox-reveal-file").is_some(),
        "lightbox header must show reveal file button"
    );
    assert!(
        visual_cx.debug_bounds("lightbox-controls-hint").is_some(),
        "lightbox must render bottom keyboard shortcut hint bar"
    );
    assert!(
        lightbox.read_with(visual_cx, |lb, _| lb.is_ready() && lb.image_count() == 2),
        "lightbox must decode full image for 2-item gallery"
    );

    // Navigate gallery and zoom/reset.
    lightbox.update(visual_cx, |lb, cx| {
        lb.select_next(cx);
        lb.zoom_in(cx);
    });
    visual_cx.run_until_parked();
    assert_eq!(lightbox.read_with(visual_cx, |lb, _| lb.current_index()), 1);
    assert!(lightbox.read_with(visual_cx, |lb, _| lb.scale() > 1.1));
    lightbox.update(visual_cx, |lb, cx| lb.reset_zoom(cx));
    assert!((lightbox.read_with(visual_cx, |lb, _| lb.scale()) - 1.0).abs() < 0.01);

    // Dismiss via Escape key and verify cleanup.
    visual_cx.simulate_keystrokes("escape");

    for _ in 0..30 {
        visual_cx.run_until_parked();
        let overlays = view.read_with(visual_cx, |v, _| v.overlays().clone());

        if !overlays.read_with(visual_cx, |o, _| o.is_image_lightbox_mounted()) {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(20))
            .await;
    }

    let overlays = view.read_with(visual_cx, |v, _| v.overlays().clone());
    assert!(!overlays.read_with(visual_cx, |o, _| o.is_image_lightbox_open()));
    assert!(!overlays.read_with(visual_cx, |o, _| o.is_image_lightbox_mounted()));
    assert_eq!(lightbox.read_with(visual_cx, |lb, _| lb.image_count()), 0);
}

#[gpui::test]
async fn dismissing_image_lightbox_via_blank_backdrop_never_selects_transcript_text(
    cx: &mut TestAppContext,
) {
    use nmd_chat_ui::clear_image_cache;
    use nmd_protocol::chat::AssistantMessageItem;

    init_test_app(cx);
    let data_dir = TempDir::new().expect("data dir");
    let project_dir = TempDir::new().expect("project dir");
    fs::write(project_dir.path().join("diagram.png"), TINY_PNG).expect("write diagram.png");
    let bridge = AppRuntime::open_in_memory(data_dir.path()).expect("open runtime");
    let blob_user = bridge
        .store_image_blob(TINY_PNG, "image/png")
        .expect("store user blob");
    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);
    visual_cx.update(|_window, cx| clear_image_cache(cx));
    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws_id = store.update(visual_cx, |s, cx| {
        s.add_workspace(
            project_dir.path().to_string_lossy().to_string(),
            Some("LightboxSelectionWS".to_string()),
            cx,
        )
        .expect("add workspace")
        .id
    });

    let chat = store.update(visual_cx, |s, cx| {
        s.create_chat(Some(ws_id), Some(ProviderId::from("claude")), None, cx)
            .expect("create chat")
    });
    visual_cx.run_until_parked();

    let chat_view = view.read_with(visual_cx, |v, cx| {
        v.workspace_view()
            .read(cx)
            .active_chat_view()
            .expect("active chat view")
    });

    let snapshot = ChatSnapshot {
        chat_id: chat.chat_id.clone(),
        cursor: ViewCursor {
            revision: 1,
            start_index: 0,
            end_index: 2,
            total_items: 2,
        },
        items: vec![
            TranscriptItem::UserMessage(Box::new(UserMessageItem {
                id: TranscriptItemId::from("u-lb-sel"),
                turn: 1,
                text: "Preview this image".to_string(),
                attachments: vec![blob_user],
                references: None,
                created_at_ms: 1_700_000_000_000,
            })),
            TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
                id: TranscriptItemId::from("a-lb-sel"),
                turn: 1,
                text: concat!(
                    "Intro text above image.\n\n",
                    "![Local Diagram](./diagram.png)\n\n",
                    "First paragraph directly below the image that must stay unselected.\n\n",
                    "Second paragraph further down in the message stream."
                )
                .to_string(),
                images: None,
                async_questions: None,
                streaming: false,
                created_at_ms: 1_700_000_001_000,
            })),
        ],
        slots: ViewSlots {
            phase: ChatPhase::Ready,
            ..ViewSlots::default()
        },
    };

    chat_view.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(snapshot, cx);
    });

    wait_until(visual_cx, 60, 10, |visual_cx| {
        visual_cx
            .debug_bounds("assistant-a-lb-sel-md-img-1-inline-img-0")
            .is_some()
            && visual_cx.debug_bounds("user-u-lb-sel-att-img-0").is_some()
    })
    .await;

    let inline_img_bounds = visual_cx
        .debug_bounds("assistant-a-lb-sel-md-img-1-inline-img-0")
        .expect("inline markdown image bounds");
    let user_thumb_bounds = visual_cx
        .debug_bounds("user-u-lb-sel-att-img-0")
        .expect("user attachment thumbnail bounds");
    let lightbox = view.read_with(visual_cx, |v, _| v.image_lightbox().clone());
    let overlays = view.read_with(visual_cx, |v, _| v.overlays().clone());

    for (label, target_pos, flush_between_backdrop_down_and_up) in [
        (
            "inline image (delayed backdrop up)",
            inline_img_bounds.center(),
            true,
        ),
        (
            "user thumbnail (immediate backdrop up)",
            user_thumb_bounds.center(),
            false,
        ),
    ] {
        // Click image to open lightbox.
        visual_cx.simulate_mouse_down(target_pos, MouseButton::Left, Modifiers::none());
        visual_cx.run_until_parked();
        visual_cx.simulate_mouse_up(target_pos, MouseButton::Left, Modifiers::none());

        wait_until(visual_cx, 60, 10, |visual_cx| {
            lightbox.read_with(visual_cx, |lb, _| lb.is_ready())
                && visual_cx.debug_bounds("image-lightbox-dialog").is_some()
        })
        .await;

        let dialog_bounds = visual_cx
            .debug_bounds("image-lightbox-dialog")
            .expect("lightbox dialog bounds");

        // Click the blank backdrop margin below the lightbox dialog.
        let backdrop_blank_pos = point(dialog_bounds.center().x, dialog_bounds.bottom() + px(12.0));
        visual_cx.simulate_mouse_down(backdrop_blank_pos, MouseButton::Left, Modifiers::none());

        if flush_between_backdrop_down_and_up {
            visual_cx.run_until_parked();
        }

        visual_cx.simulate_mouse_up(backdrop_blank_pos, MouseButton::Left, Modifiers::none());
        visual_cx.run_until_parked();
        assert!(
            !overlays.read_with(visual_cx, |o, _| o.is_image_lightbox_open()),
            "{label}: clicking blank backdrop must close lightbox"
        );

        assert_eq!(
            chat_view.read_with(visual_cx, |p, _| p.selected_text()),
            "",
            "{label}: dismissing lightbox via blank backdrop must not select text beneath image"
        );

        // Wait for exit transition to unmount before next iteration.
        for _ in 0..30 {
            visual_cx.run_until_parked();

            if !overlays.read_with(visual_cx, |o, _| o.is_image_lightbox_mounted()) {
                break;
            }

            visual_cx
                .background_executor
                .timer(Duration::from_millis(20))
                .await;
        }
    }
}

#[gpui::test]
async fn mermaid_diagrams_render_toggle_fallback_and_open_lightbox(cx: &mut TestAppContext) {
    init_test_app(cx);
    let data_dir = TempDir::new().expect("data dir");
    let project_dir = TempDir::new().expect("project dir");
    let bridge = AppRuntime::open_in_memory(data_dir.path()).expect("open runtime");

    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);
    visual_cx.update(|_window, cx| clear_mermaid_cache(cx));
    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws_id = store.update(visual_cx, |s, cx| {
        s.add_workspace(
            project_dir.path().to_string_lossy().to_string(),
            Some("MermaidWS".to_string()),
            cx,
        )
        .expect("add workspace")
        .id
    });

    let chat = store.update(visual_cx, |s, cx| {
        s.create_chat(Some(ws_id), Some(ProviderId::from("claude")), None, cx)
            .expect("create chat")
    });
    visual_cx.run_until_parked();

    let chat_view = view.read_with(visual_cx, |v, cx| {
        v.workspace_view()
            .read(cx)
            .active_chat_view()
            .expect("active chat view")
    });

    // Unclosed mermaid fence during streaming must remain plain code and skip diagram rendering.
    let streaming_snapshot = ChatSnapshot {
        chat_id: chat.chat_id.clone(),
        cursor: ViewCursor {
            revision: 1,
            start_index: 0,
            end_index: 1,
            total_items: 1,
        },
        items: vec![TranscriptItem::AssistantMessage(Box::new(
            AssistantMessageItem {
                id: TranscriptItemId::from("a-mmd"),
                turn: 1,
                text: "```mermaid\nflowchart LR\n  A[输入] --> B[渲染]".to_string(),
                images: None,
                async_questions: None,
                streaming: true,
                created_at_ms: 1_700_000_000_000,
            },
        ))],
        slots: ViewSlots {
            phase: ChatPhase::Prompting,
            ..ViewSlots::default()
        },
    };

    chat_view.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(streaming_snapshot, cx);
    });
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("assistant-a-mmd-mermaid-card-0")
            .is_none(),
        "streaming unclosed mermaid block must stay plain code"
    );

    // Finalized message containing one valid CJK flowchart and one invalid mermaid block.
    let final_snapshot = ChatSnapshot {
        chat_id: chat.chat_id.clone(),
        cursor: ViewCursor {
            revision: 2,
            start_index: 0,
            end_index: 1,
            total_items: 1,
        },
        items: vec![TranscriptItem::AssistantMessage(Box::new(
            AssistantMessageItem {
                id: TranscriptItemId::from("a-mmd"),
                turn: 1,
                text: concat!(
                    "```mermaid\nflowchart LR\n  A[用户输入] --> B[后台渲染]\n```\n\n",
                    "```mermaid\nnot_a_real_diagram_kind_xyz\n  ??? -> !!!\n```"
                )
                .to_string(),
                images: None,
                async_questions: None,
                streaming: false,
                created_at_ms: 1_700_000_000_000,
            },
        ))],
        slots: ViewSlots {
            phase: ChatPhase::Ready,
            ..ViewSlots::default()
        },
    };

    chat_view.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(final_snapshot, cx);
    });

    wait_until(visual_cx, 80, 15, |visual_cx| {
        visual_cx
            .debug_bounds("assistant-a-mmd-mermaid-img-0")
            .is_some()
            && visual_cx
                .debug_bounds("assistant-a-mmd-mermaid-fallback-1")
                .is_some()
    })
    .await;

    assert!(
        visual_cx
            .debug_bounds("assistant-a-mmd-mermaid-card-0")
            .is_some(),
        "valid mermaid diagram card must render"
    );
    assert!(
        visual_cx
            .debug_bounds("assistant-a-mmd-mermaid-img-0")
            .is_some(),
        "valid mermaid diagram raster image must render"
    );
    assert!(
        visual_cx
            .debug_bounds("assistant-a-mmd-mermaid-fallback-1")
            .is_some(),
        "invalid mermaid syntax must fall back to highlighted code with notice banner"
    );

    // Toggle valid diagram card to Code mode and verify diagram image unmounts.
    click_debug(visual_cx, "assistant-a-mmd-mermaid-code-tab-0");

    assert!(
        visual_cx
            .debug_bounds("assistant-a-mmd-mermaid-img-0")
            .is_none(),
        "switching to Code mode must unmount diagram image"
    );

    // Toggle back to Diagram mode and verify immediate cache hit.
    click_debug(visual_cx, "assistant-a-mmd-mermaid-diagram-tab-0");
    let stage_bounds = visual_cx
        .debug_bounds("assistant-a-mmd-mermaid-img-0")
        .expect("mermaid diagram image must reappear from cache");

    // Click diagram to open unified Lightbox in Mermaid mode.
    visual_cx.simulate_click(stage_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();
    let lightbox = view.read_with(visual_cx, |v, _| v.image_lightbox().clone());

    assert!(
        visual_cx.debug_bounds("image-lightbox-dialog").is_some(),
        "mermaid lightbox dialog must open"
    );
    assert!(
        visual_cx.debug_bounds("lightbox-copy-source").is_some(),
        "mermaid lightbox must expose copy source button"
    );
    assert!(lightbox.read_with(visual_cx, |lb, _| lb.is_mermaid()));
    assert_eq!(
        lightbox.read_with(visual_cx, |lb, _| lb.mermaid_raster_tier()),
        Some(1.0)
    );

    // Zoom past 1.25x and wait for 150ms debounced 2x vector re-rasterization.
    lightbox.update(visual_cx, |lb, cx| {
        lb.zoom_in(cx);
        lb.zoom_in(cx);
    });
    wait_until(visual_cx, 40, 25, |visual_cx| {
        lightbox.read_with(visual_cx, |lb, _| lb.mermaid_raster_tier()) == Some(2.0)
    })
    .await;

    assert_eq!(
        lightbox.read_with(visual_cx, |lb, _| lb.mermaid_raster_tier()),
        Some(2.0),
        "zooming past 1.25x must upgrade mermaid vector raster tier to 2x"
    );

    // Dismiss via Escape and verify cleanup.
    visual_cx.simulate_keystrokes("escape");

    for _ in 0..30 {
        visual_cx.run_until_parked();
        let overlays = view.read_with(visual_cx, |v, _| v.overlays().clone());

        if !overlays.read_with(visual_cx, |o, _| o.is_image_lightbox_mounted()) {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(20))
            .await;
    }

    let overlays = view.read_with(visual_cx, |v, _| v.overlays().clone());
    assert!(!overlays.read_with(visual_cx, |o, _| o.is_image_lightbox_open()));
    assert!(!overlays.read_with(visual_cx, |o, _| o.is_image_lightbox_mounted()));
    assert!(!lightbox.read_with(visual_cx, |lb, _| lb.is_mermaid()));
    visual_cx.update(|_window, cx| clear_mermaid_cache(cx));
}

#[gpui::test]
async fn topbar_more_menu_markdown_copy_and_file_export(cx: &mut TestAppContext) {
    struct SimpleEchoClient {
        events_tx: mpsc::UnboundedSender<ClientEvent>,
    }

    impl TestAgentClient for SimpleEchoClient {
        fn send_prompt(
            &self,
            _external_chat_id: ExternalChatId,
            submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
            let tx = self.events_tx.clone();

            Box::pin(async move {
                let _ = tx.send(ClientEvent::AssistantTextDelta {
                    delta: format!("Here is the architecture for: {}", submission.text),
                });

                Ok(PromptOutcome {
                    stop_reason: PromptStopReason::EndTurn,
                    usage: None,
                })
            })
        }
    }

    init_test_app(cx);
    let data_dir = TempDir::new().expect("data dir");
    let ws1_dir = TempDir::new().expect("ws1 dir");
    let factory = simple_client_factory(|events_tx| SimpleEchoClient { events_tx });
    let bridge = AppRuntime::open_in_memory_with_factory(data_dir.path(), Some(factory))
        .expect("in-memory bridge");
    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);
    wait_for_runtime(&bridge, visual_cx).await;
    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws1 = store.update(visual_cx, |s, cx| {
        s.add_workspace(
            ws1_dir.path().to_string_lossy().to_string(),
            Some("Alpha Project".to_string()),
            cx,
        )
        .expect("add ws1")
    });

    let provider_id = store.read_with(visual_cx, |s, _| {
        s.default_provider().expect("default provider").id.clone()
    });

    let _chat = store.update(visual_cx, |s, cx| {
        s.create_chat(
            Some(ws1.id.clone()),
            Some(provider_id),
            Some("Export Architecture".to_string()),
            cx,
        )
        .expect("create chat")
    });

    visual_cx.run_until_parked();

    let (chat_view, composer) = view.read_with(visual_cx, |v, cx| {
        let ws = v.workspace_view().read(cx);
        (
            ws.active_chat_view().expect("active chat view"),
            ws.composer_view().clone(),
        )
    });

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Explain architecture", window, cx);
        composer.submit_current(window, cx);
    });

    for _ in 0..120 {
        visual_cx.run_until_parked();

        let footers = chat_view.read_with(visual_cx, |pane, _| {
            pane.rows()
                .iter()
                .filter(|row| matches!(row.as_ref(), PreparedRow::TurnFooter(_)))
                .count()
        });

        if footers >= 1 {
            break;
        }

        visual_cx
            .background_executor
            .timer(Duration::from_millis(15))
            .await;
    }

    // 1. Open Topbar More Menu -> Copy as Markdown -> verify clipboard content.
    click_debug_no_park(visual_cx, "topbar-more-menu-trigger");
    visual_cx.run_until_parked();
    assert!(visual_cx.debug_bounds("topbar-rename-chat").is_some());
    click_debug(visual_cx, "topbar-copy-md");

    wait_until(visual_cx, 40, 15, |vcx| {
        vcx.read_from_clipboard()
            .and_then(|item| item.text())
            .is_some()
    })
    .await;

    let clipboard_text = visual_cx
        .read_from_clipboard()
        .and_then(|item| item.text())
        .expect("copied markdown in clipboard");
    assert!(clipboard_text.contains("# Export Architecture"));
    assert!(clipboard_text.contains("- **Workspace:** Alpha Project"));
    assert!(clipboard_text.contains("## User\n\nExplain architecture"));
    assert!(
        clipboard_text
            .contains("## Assistant\n\nHere is the architecture for: Explain architecture")
    );

    // 2. Reopen Topbar More Menu -> Export as Markdown -> simulate Save dialog -> verify file.
    // Let the Copy toast auto-dismiss so the top-right ToastViewport does not occlude the menu.
    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(4_500));
    visual_cx.run_until_parked();
    click_debug(visual_cx, "topbar-more-menu-trigger");

    click_debug(visual_cx, "topbar-export-md");
    let prompted = wait_until(visual_cx, 40, 15, |vcx| vcx.did_prompt_for_new_path()).await;
    assert!(
        prompted,
        "export action must invoke native save path prompt"
    );

    let exported_path = ws1_dir.path().join("exported-chat.md");
    let target_for_prompt = exported_path.clone();
    visual_cx.simulate_new_path_selection(move |_dir| Some(target_for_prompt));
    wait_until(visual_cx, 40, 15, |_visual_cx| exported_path.is_file()).await;
    let written = fs::read_to_string(&exported_path).expect("read exported markdown file");
    assert!(written.contains("# Export Architecture"));
    assert!(written.contains("Here is the architecture for: Explain architecture"));
}
