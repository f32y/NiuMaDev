use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use gpui::{SharedString, TestAppContext};
use nmd_base::id::{BlobId, ToolCallId, TranscriptItemId};
use nmd_chat_ui::{
    ChatViewEvent, ImageByteLoader, ImageLightboxRequest, ImageSourceRef, LoadedImageBytes,
    LocalFileStamp, PreparedRow, WorkStep, clear_image_cache,
};
use nmd_protocol::chat::{
    BlobRef, ChatPhase, ToolCallItem, ToolCallStatus, ToolCallType, ToolLocation, TranscriptItem,
    TurnOutcome, ViewOp,
};
use parking_lot::Mutex;

use super::common::{
    ChatViewHarness, TINY_PNG, assistant_item, make_png, tool_item, turn_status_item, user_item,
};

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
