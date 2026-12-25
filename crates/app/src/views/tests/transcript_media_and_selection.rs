use std::fs;
use std::time::Duration;

use gpui::{Modifiers, MouseButton, TestAppContext, point, px};
use nmd_base::id::ProviderId;
use nmd_chat::test_support::{ScriptedAgentClient, ScriptedAgentFactoryExt, TurnScript};
use nmd_chat_ui::{PreparedRow, clear_image_cache, clear_mermaid_cache};
use nmd_protocol::chat::{ChatPhase, ToolCallStatus, TranscriptItem};
use nmd_protocol::fixtures::{
    ChatSnapshotBuilder, TINY_PNG, assistant_msg, assistant_msg_with_images, tool_call, user_msg,
    user_msg_with_attachments,
};
use tempfile::TempDir;

use super::super::test_support::{
    AppTestHarness, click_debug, click_debug_no_park, make_solid_png, pump_until, wait_until,
};

async fn wait_lightbox_unmounted(harness: &mut AppTestHarness<'_>) {
    let overlays = harness.overlays();

    assert!(
        wait_until(harness.visual_cx, 40, 20, |vcx| {
            !overlays.read_with(vcx, |o, _| o.is_image_lightbox_mounted())
        })
        .await,
        "image lightbox must unmount after dismiss"
    );
}

#[gpui::test]
async fn transcript_cross_block_selection_menus_quote_copy_and_links_roundtrip(
    cx: &mut TestAppContext,
) {
    let mut h = AppTestHarness::new(cx);
    let workspace_dir = h.temp_dir.path().join("sel-repo");
    fs::create_dir_all(workspace_dir.join("src")).expect("create workspace src dir");
    fs::write(workspace_dir.join("src/main.rs"), "fn main() {}\n").expect("write main.rs");

    let (_ws, chat) = h.create_workspace_and_chat(
        &workspace_dir,
        Some("SelRepo"),
        None,
        Some("Selection Chat"),
    );

    let chat_view = h.active_chat_view();
    let composer_view = h.composer();

    let md = concat!(
        "Intro paragraph with [src/main.rs](src/main.rs) and [Zed](https://zed.dev).\n\n",
        "```rust\nfn main() {\n    println!(\"hello\");\n}\n```\n\n",
        "Closing paragraph text.\n\n",
        "src/main.rs\n\n",
        "https://zed.dev/docs"
    );

    let snapshot = ChatSnapshotBuilder::new(chat.chat_id.clone())
        .revision(1)
        .phase(ChatPhase::Ready)
        .title("Selection Chat")
        .items(vec![
            user_msg("u-sel-1", 1, "Review the code"),
            assistant_msg("a-sel-1", 1, md),
        ])
        .build();

    chat_view.update(h.visual_cx, |pane, cx| pane.apply_snapshot(snapshot, cx));
    h.visual_cx.run_until_parked();

    // 1. Drag across paragraph 0 -> code block 1 -> paragraph 2 inside row 1.
    let p0 = chat_view
        .read_with(h.visual_cx, |pane, _| pane.segment_bounds(1, 0))
        .expect("paragraph 0 bounds");
    let p2 = chat_view
        .read_with(h.visual_cx, |pane, _| pane.segment_bounds(1, 2))
        .expect("paragraph 2 bounds");
    let drag_start = point(p0.left() + px(4.0), p0.center().y);
    let drag_end = point(p2.right() - px(4.0), p2.center().y);
    h.drag(drag_start, drag_end);

    let cross_text = chat_view.read_with(h.visual_cx, |pane, _| pane.selected_text());

    assert!(
        cross_text.contains("Intro paragraph")
            && cross_text.contains("fn main()")
            && cross_text.contains("Closing")
    );
    assert!(h.bounds("transcript-selection-menu").is_some());
    assert!(h.bounds("selection-menu-copy").is_some());
    assert!(h.bounds("selection-menu-quote").is_some());
    assert!(h.bounds("selection-menu-open-file").is_none());

    // Keyboard Cmd+C / Ctrl+C copies selection directly to clipboard.
    h.visual_cx
        .simulate_keystrokes(if cfg!(target_os = "macos") {
            "cmd-c"
        } else {
            "ctrl-c"
        });

    h.visual_cx.run_until_parked();

    assert_eq!(
        h.visual_cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .as_deref(),
        Some(cross_text.as_str())
    );

    // Drag again and click Quote -> inserts formatted blockquote into Composer.
    h.drag(drag_start, drag_end);
    h.click("selection-menu-quote");
    let draft_after_quote = composer_view.read_with(h.visual_cx, |c, cx| c.draft_text(cx));
    assert!(draft_after_quote.starts_with("> ") && draft_after_quote.contains("fn main()"));
    assert!(h.bounds("transcript-selection-menu").is_none());

    // 2. Selecting a local file path shows Open File + Add @Ref and adds a workspace reference.
    let path_bounds = chat_view
        .read_with(h.visual_cx, |pane, _| pane.segment_bounds(1, 3))
        .expect("local path paragraph bounds");
    h.drag(
        point(path_bounds.left() + px(1.0), path_bounds.center().y),
        point(path_bounds.right() - px(1.0), path_bounds.center().y),
    );
    assert!(h.bounds("selection-menu-open-file").is_some());
    h.click("selection-menu-add-ref");

    let _ = pump_until(h.visual_cx, |vcx| {
        composer_view.read_with(vcx, |c, _| !c.references().is_empty())
    })
    .await;
    let refs = composer_view.read_with(h.visual_cx, |c, _| c.references().to_vec());
    assert_eq!(refs.len(), 1);
    assert_eq!(refs[0].relative_path, "src/main.rs");

    // 3. Selecting an external URL shows Open Link.
    let url_bounds = chat_view
        .read_with(h.visual_cx, |pane, _| pane.segment_bounds(1, 4))
        .expect("url paragraph bounds");
    h.drag(
        point(url_bounds.left() + px(1.0), url_bounds.center().y),
        point(url_bounds.right() - px(1.0), url_bounds.center().y),
    );
    assert!(h.bounds("selection-menu-open-link").is_some());

    // 4. Left-clicking an inline local Markdown link opens LinkMenu with local file actions.
    let local_link = chat_view
        .read_with(h.visual_cx, |pane, _| pane.link_bounds("src/main.rs"))
        .expect("local link bounds");
    h.visual_cx
        .simulate_click(local_link.center(), Modifiers::none());
    h.visual_cx.run_until_parked();

    for sel in [
        "transcript-link-menu",
        "link-menu-open-file",
        "link-menu-reveal",
        "link-menu-add-ref",
        "link-menu-copy-path",
    ] {
        assert!(h.bounds(sel).is_some(), "expected `{sel}`");
    }

    h.click("link-menu-copy-relative");
    assert!(h.bounds("transcript-link-menu").is_none());
    assert_eq!(
        h.visual_cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .as_deref(),
        Some("src/main.rs")
    );

    // 5. Left-clicking an inline external Markdown link opens external LinkMenu; Escape dismisses.
    let ext_link = chat_view
        .read_with(h.visual_cx, |pane, _| pane.link_bounds("https://zed.dev"))
        .expect("external link bounds");
    h.visual_cx
        .simulate_click(ext_link.center(), Modifiers::none());
    h.visual_cx.run_until_parked();
    assert!(h.bounds("transcript-link-menu").is_some());
    assert!(h.bounds("link-menu-open-external").is_some());
    assert!(h.bounds("link-menu-copy-url").is_some());

    h.visual_cx.simulate_keystrokes("escape");
    h.visual_cx.run_until_parked();
    assert!(h.bounds("transcript-link-menu").is_none());
}

#[gpui::test]
async fn transcript_images_render_across_all_four_sources_and_open_lightbox(
    cx: &mut TestAppContext,
) {
    let mut h = AppTestHarness::builder().raw().mount(cx);
    let project_dir = TempDir::new().expect("project dir");
    fs::write(project_dir.path().join("diagram.png"), TINY_PNG).expect("write diagram.png");
    let second_png = make_solid_png(2, 2, [220, 40, 40, 255]);

    let blob_user_1 = h
        .runtime
        .store_image_blob(TINY_PNG, "image/png")
        .expect("store user blob 1");
    let blob_user_2 = h
        .runtime
        .store_image_blob(&second_png, "image/png")
        .expect("store user blob 2");

    let blob_assistant = h
        .runtime
        .store_image_blob(&second_png, "image/png")
        .expect("store assistant blob");
    let blob_tool = h
        .runtime
        .store_image_blob(TINY_PNG, "image/png")
        .expect("store tool blob");

    h.visual_cx.update(|_window, cx| clear_image_cache(cx));

    let (_ws, chat) = h.create_workspace_and_chat(
        project_dir.path(),
        Some("ImageWS"),
        Some(ProviderId::from("claude")),
        None,
    );

    let chat_view = h.active_chat_view();

    let mut tc = tool_call("tc-img", 1, "screenshot", ToolCallStatus::Completed);

    if let TranscriptItem::ToolCall(item) = &mut tc {
        item.images = Some(vec![blob_tool]);
    }

    let snapshot = ChatSnapshotBuilder::new(chat.chat_id.clone())
        .revision(1)
        .phase(ChatPhase::Ready)
        .items(vec![
            user_msg_with_attachments(
                "u-img",
                1,
                "Check these screenshots",
                vec![blob_user_1, blob_user_2],
            ),
            tc,
            assistant_msg_with_images(
                "a-img",
                1,
                "Local preview:\n\n![Local Diagram](./diagram.png)\n\n![External Pic](https://example.com/pic.png)",
                Some(vec![blob_assistant]),
                false,
            ),
        ])
        .build();

    chat_view.update(h.visual_cx, |pane, cx| pane.apply_snapshot(snapshot, cx));

    assert!(
        wait_until(h.visual_cx, 40, 10, |vcx| {
            vcx.debug_bounds("user-u-img-att-img-0").is_some()
                && vcx
                    .debug_bounds("assistant-a-img-resp-inline-img-0")
                    .is_some()
        })
        .await
    );

    for sel in [
        "user-u-img-att-img-0",
        "user-u-img-att-img-1",
        "assistant-a-img-resp-inline-img-0",
        "assistant-a-img-md-img-1-inline-img-0",
        "assistant-a-img-ext-img-2",
    ] {
        assert!(h.bounds(sel).is_some(), "expected `{sel}` to render");
    }

    // Click first user thumbnail to open multi-image lightbox.
    h.click("user-u-img-att-img-0");
    let lightbox = h.view.update(h.visual_cx, |v, cx| v.image_lightbox(cx));

    assert!(
        wait_until(h.visual_cx, 60, 10, |vcx| {
            lightbox.read_with(vcx, |lb, _| lb.is_ready())
        })
        .await
    );

    for sel in [
        "image-lightbox-dialog",
        "lightbox-counter",
        "lightbox-open-file",
        "lightbox-reveal-file",
        "lightbox-controls-hint",
    ] {
        assert!(h.bounds(sel).is_some(), "expected lightbox `{sel}`");
    }

    assert!(lightbox.read_with(h.visual_cx, |lb, _| lb.is_ready() && lb.image_count() == 2));

    // Navigate gallery and zoom/reset.
    lightbox.update(h.visual_cx, |lb, cx| {
        lb.select_next(cx);
        lb.zoom_in(cx);
    });
    h.visual_cx.run_until_parked();
    assert_eq!(
        lightbox.read_with(h.visual_cx, |lb, _| lb.current_index()),
        1
    );
    assert!(lightbox.read_with(h.visual_cx, |lb, _| lb.scale() > 1.1));
    lightbox.update(h.visual_cx, |lb, cx| lb.reset_zoom(cx));
    assert!((lightbox.read_with(h.visual_cx, |lb, _| lb.scale()) - 1.0).abs() < 0.01);

    // Dismiss via Escape key and verify cleanup.
    h.visual_cx.simulate_keystrokes("escape");
    wait_lightbox_unmounted(&mut h).await;
    let overlays = h.overlays();
    assert!(!overlays.read_with(h.visual_cx, |o, _| o.is_image_lightbox_open()));
    assert_eq!(lightbox.read_with(h.visual_cx, |lb, _| lb.image_count()), 0);
}

#[gpui::test]
async fn dismissing_image_lightbox_via_blank_backdrop_never_selects_transcript_text(
    cx: &mut TestAppContext,
) {
    let mut h = AppTestHarness::builder().raw().mount(cx);
    let project_dir = TempDir::new().expect("project dir");
    fs::write(project_dir.path().join("diagram.png"), TINY_PNG).expect("write diagram.png");
    let blob_user = h
        .runtime
        .store_image_blob(TINY_PNG, "image/png")
        .expect("store user blob");

    h.visual_cx.update(|_window, cx| clear_image_cache(cx));

    let (_ws, chat) = h.create_workspace_and_chat(
        project_dir.path(),
        Some("LightboxSelectionWS"),
        Some(ProviderId::from("claude")),
        None,
    );

    let chat_view = h.active_chat_view();

    let snapshot = ChatSnapshotBuilder::new(chat.chat_id.clone())
        .revision(1)
        .phase(ChatPhase::Ready)
        .items(vec![
            user_msg_with_attachments("u-lb-sel", 1, "Preview this image", vec![blob_user]),
            assistant_msg(
                "a-lb-sel",
                1,
                concat!(
                    "Intro text above image.\n\n",
                    "![Local Diagram](./diagram.png)\n\n",
                    "First paragraph directly below the image that must stay unselected.\n\n",
                    "Second paragraph further down in the message stream."
                ),
            ),
        ])
        .build();

    chat_view.update(h.visual_cx, |pane, cx| pane.apply_snapshot(snapshot, cx));

    assert!(
        wait_until(h.visual_cx, 60, 10, |vcx| {
            vcx.debug_bounds("assistant-a-lb-sel-md-img-1-inline-img-0")
                .is_some()
                && vcx.debug_bounds("user-u-lb-sel-att-img-0").is_some()
        })
        .await
    );

    let inline_pos = h
        .bounds("assistant-a-lb-sel-md-img-1-inline-img-0")
        .expect("inline markdown image bounds")
        .center();
    let user_pos = h
        .bounds("user-u-lb-sel-att-img-0")
        .expect("user attachment thumbnail bounds")
        .center();
    let lightbox = h.view.update(h.visual_cx, |v, cx| v.image_lightbox(cx));
    let overlays = h.overlays();

    for (label, target_pos, flush_mid_click) in [
        ("inline image (delayed backdrop up)", inline_pos, true),
        ("user thumbnail (immediate backdrop up)", user_pos, false),
    ] {
        h.visual_cx
            .simulate_mouse_down(target_pos, MouseButton::Left, Modifiers::none());
        h.visual_cx.run_until_parked();
        h.visual_cx
            .simulate_mouse_up(target_pos, MouseButton::Left, Modifiers::none());

        assert!(
            wait_until(h.visual_cx, 60, 10, |vcx| {
                lightbox.read_with(vcx, |lb, _| lb.is_ready())
                    && vcx.debug_bounds("image-lightbox-dialog").is_some()
            })
            .await
        );

        let dialog_bounds = h
            .bounds("image-lightbox-dialog")
            .expect("lightbox dialog bounds");
        let backdrop_pos = point(dialog_bounds.center().x, dialog_bounds.bottom() + px(12.0));
        h.visual_cx
            .simulate_mouse_down(backdrop_pos, MouseButton::Left, Modifiers::none());

        if flush_mid_click {
            h.visual_cx.run_until_parked();
        }

        h.visual_cx
            .simulate_mouse_up(backdrop_pos, MouseButton::Left, Modifiers::none());
        h.visual_cx.run_until_parked();
        assert!(
            !overlays.read_with(h.visual_cx, |o, _| o.is_image_lightbox_open()),
            "{label}: clicking blank backdrop must close lightbox"
        );
        assert_eq!(
            chat_view.read_with(h.visual_cx, |p, _| p.selected_text()),
            "",
            "{label}: dismissing lightbox via blank backdrop must not select text beneath image"
        );

        wait_lightbox_unmounted(&mut h).await;
    }
}

#[gpui::test]
async fn mermaid_diagrams_render_toggle_fallback_and_open_lightbox(cx: &mut TestAppContext) {
    let mut h = AppTestHarness::builder().raw().mount(cx);
    let project_dir = TempDir::new().expect("project dir");
    h.visual_cx.update(|_window, cx| clear_mermaid_cache(cx));

    let (_ws, chat) = h.create_workspace_and_chat(
        project_dir.path(),
        Some("MermaidWS"),
        Some(ProviderId::from("claude")),
        None,
    );

    let chat_view = h.active_chat_view();

    // Unclosed mermaid fence during streaming must remain plain code and skip diagram rendering.
    let streaming_snapshot = ChatSnapshotBuilder::new(chat.chat_id.clone())
        .revision(1)
        .phase(ChatPhase::Prompting)
        .items(vec![assistant_msg_with_images(
            "a-mmd",
            1,
            "```mermaid\nflowchart LR\n  A[输入] --> B[渲染]",
            None,
            true,
        )])
        .build();

    chat_view.update(h.visual_cx, |pane, cx| {
        pane.apply_snapshot(streaming_snapshot, cx);
    });
    h.visual_cx.run_until_parked();
    assert!(h.bounds("assistant-a-mmd-mermaid-card-0").is_none());

    // Finalized message containing one valid CJK flowchart and one invalid mermaid block.
    let final_snapshot = ChatSnapshotBuilder::new(chat.chat_id.clone())
        .revision(2)
        .phase(ChatPhase::Ready)
        .items(vec![assistant_msg(
            "a-mmd",
            1,
            concat!(
                "```mermaid\nflowchart LR\n  A[用户输入] --> B[后台渲染]\n```\n\n",
                "```mermaid\nnot_a_real_diagram_kind_xyz\n  ??? -> !!!\n```"
            ),
        )])
        .build();

    chat_view.update(h.visual_cx, |pane, cx| {
        pane.apply_snapshot(final_snapshot, cx);
    });

    assert!(
        wait_until(h.visual_cx, 80, 15, |vcx| {
            vcx.debug_bounds("assistant-a-mmd-mermaid-img-0").is_some()
                && vcx
                    .debug_bounds("assistant-a-mmd-mermaid-fallback-1")
                    .is_some()
        })
        .await
    );
    assert!(h.bounds("assistant-a-mmd-mermaid-card-0").is_some());

    // Toggle valid diagram card to Code mode and back to Diagram mode.
    h.click("assistant-a-mmd-mermaid-code-tab-0");
    assert!(h.bounds("assistant-a-mmd-mermaid-img-0").is_none());
    h.click("assistant-a-mmd-mermaid-diagram-tab-0");
    h.click("assistant-a-mmd-mermaid-img-0");

    let lightbox = h.view.update(h.visual_cx, |v, cx| v.image_lightbox(cx));
    assert!(h.bounds("image-lightbox-dialog").is_some());
    assert!(h.bounds("lightbox-copy-source").is_some());
    assert!(lightbox.read_with(h.visual_cx, |lb, _| lb.is_mermaid()));
    assert_eq!(
        lightbox.read_with(h.visual_cx, |lb, _| lb.mermaid_raster_tier()),
        Some(1.0)
    );

    // Zoom past 1.25x and wait for 150ms debounced 2x vector re-rasterization.
    lightbox.update(h.visual_cx, |lb, cx| {
        lb.zoom_in(cx);
        lb.zoom_in(cx);
    });

    assert!(
        wait_until(h.visual_cx, 40, 25, |vcx| {
            lightbox.read_with(vcx, |lb, _| lb.mermaid_raster_tier()) == Some(2.0)
        })
        .await
    );

    // Dismiss via Escape and verify cleanup.
    h.visual_cx.simulate_keystrokes("escape");
    wait_lightbox_unmounted(&mut h).await;
    assert!(!lightbox.read_with(h.visual_cx, |lb, _| lb.is_mermaid()));
    h.visual_cx.update(|_window, cx| clear_mermaid_cache(cx));
}

#[gpui::test]
async fn topbar_more_menu_markdown_copy_and_file_export(cx: &mut TestAppContext) {
    let (factory, _handle) = ScriptedAgentClient::builder()
        .default_turn(|sub| {
            TurnScript::Reply(format!("Here is the architecture for: {}", sub.text))
        })
        .build_factory();

    let mut h = AppTestHarness::with_factory(factory, cx);
    h.wait_ready().await;

    let ws1_dir = TempDir::new().expect("ws1 dir");
    let store = h.store();
    let provider_id = store.read_with(h.visual_cx, |s, _| {
        s.default_provider().expect("default provider").id.clone()
    });

    h.create_workspace_and_chat(
        ws1_dir.path(),
        Some("Alpha Project"),
        Some(provider_id),
        Some("Export Architecture"),
    );

    let chat_view = h.active_chat_view();
    h.submit_prompt("Explain architecture");

    assert!(
        wait_until(h.visual_cx, 120, 15, |vcx| {
            chat_view.read_with(vcx, |pane, _| {
                pane.rows()
                    .iter()
                    .any(|row| matches!(row.as_ref(), PreparedRow::TurnFooter(_)))
            })
        })
        .await
    );

    // 1. Open Topbar More Menu -> Copy as Markdown -> verify clipboard content.
    click_debug_no_park(h.visual_cx, "topbar-more-menu-trigger");
    h.visual_cx.run_until_parked();
    assert!(h.bounds("topbar-rename-chat").is_some());
    click_debug(h.visual_cx, "topbar-copy-md");

    assert!(
        wait_until(h.visual_cx, 40, 15, |vcx| {
            vcx.read_from_clipboard()
                .and_then(|item| item.text())
                .is_some()
        })
        .await
    );

    let clipboard_text = h
        .visual_cx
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
    h.visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(4_500));
    h.visual_cx.run_until_parked();
    h.click("topbar-more-menu-trigger");
    h.click("topbar-export-md");

    assert!(wait_until(h.visual_cx, 40, 15, |vcx| vcx.did_prompt_for_new_path()).await);
    let exported_path = ws1_dir.path().join("exported-chat.md");
    let target_for_prompt = exported_path.clone();
    h.visual_cx
        .simulate_new_path_selection(move |_dir| Some(target_for_prompt));
    assert!(wait_until(h.visual_cx, 40, 15, |_| exported_path.is_file()).await);

    let written = fs::read_to_string(&exported_path).expect("read exported markdown file");
    assert!(written.contains("# Export Architecture"));
    assert!(written.contains("Here is the architecture for: Explain architecture"));
}
