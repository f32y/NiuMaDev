use std::fs;
use std::path::Path;
use std::sync::Arc;

use gpui::{
    ClipboardEntry, ClipboardItem, ClipboardString, ExternalPaths, Focusable, Image, ImageFormat,
    Modifiers, MouseButton, TestAppContext, VisualTestContext, point, px,
};
use image::ImageFormat as RasterImageFormat;
use nmd_base::id::{ChatId, ProviderId};
use nmd_chat::agent_client::{PromptOutcome, PromptStopReason};
use nmd_chat::test_support::{ScriptedAgentClient, TurnScript, fn_client_factory};
use nmd_protocol::chat::{
    ChatConfigOption, ChatPatch, ChatPhase, ConfigSelectOption, FileReference, FileReferenceType,
    SlashCommand, ViewOp, ViewSlotPatch, ViewSlots,
};
use nmd_protocol::fixtures::{
    ChatSnapshotBuilder, assistant_msg_at, select_config_option, user_msg_at,
};
use nmd_protocol::provider::ProviderType;
use nmd_protocol::workspace::ChatLifecycle;
use nmd_storage::provider::{PromptCacheTtl, ProviderApiConfig};
use nmd_ui::EditPaste;
use parking_lot::Mutex;
use tempfile::TempDir;

use super::super::test_support::{
    AppTestHarness, make_solid_image, pump_until, settle_background, wait_until,
};
use super::helpers::{TINY_PNG, mock_capture_factory};
use crate::app_runtime::{AppRuntime, now_ms};
use crate::views::composer_view::{ComposerEvent, ComposerSessionState};

#[gpui::test]
async fn composer_at_mention_slash_completion_and_image_attachments_roundtrip(
    cx: &mut TestAppContext,
) {
    let project_dir = TempDir::new().expect("project dir");
    fs::create_dir_all(project_dir.path().join("src")).expect("create src");

    fs::write(
        project_dir.path().join("src/alpha.rs"),
        "pub fn alpha() {}\n",
    )
    .expect("alpha.rs");

    fs::write(project_dir.path().join("src/beta.rs"), "pub fn beta() {}\n").expect("beta.rs");
    fs::write(project_dir.path().join("shot.png"), TINY_PNG).expect("shot.png");

    let captured = Arc::new(Mutex::new(Vec::new()));

    let mut h = AppTestHarness::builder()
        .raw()
        .with_factory(mock_capture_factory(Arc::clone(&captured)))
        .mount_ready(cx)
        .await;

    let (_, chat) = h.create_workspace_and_chat(
        project_dir.path(),
        Some("RichComposer"),
        None,
        Some("Composer Test"),
    );

    let chat_view = h.active_chat_view();
    let composer = h.composer();

    // Inject slash commands into ChatView slots to exercise `/` completion immediately.
    chat_view.update(h.visual_cx, |pane, cx| {
        pane.apply_patches_batch(
            &[ChatPatch {
                chat_id: chat.chat_id.clone(),
                from_revision: 0,
                to_revision: 1,
                ops: vec![ViewOp::ReplaceSlot {
                    slot: ViewSlotPatch::Commands(vec![
                        SlashCommand::command("review", "Review current changes"),
                        SlashCommand::command("compact", "Summarize conversation context"),
                    ]),
                }],
            }],
            cx,
        );
    });

    h.park();

    // 1. Slash command completion (`/` merges built-in + agent commands; `/comp` -> `/compact `).
    h.set_draft("/");
    assert!(h.bounds("composer-completion-popup").is_some());
    assert_eq!(
        composer.read_with(h.visual_cx, |c, _| c.completion_item_count()),
        9
    );
    assert!(h.bounds("completion-builtin-badge:new").is_some());

    h.set_draft("/com");
    assert_eq!(
        composer.read_with(h.visual_cx, |c, _| c.completion_item_count()),
        1
    );

    composer.update_in(h.visual_cx, |composer, window, cx| {
        composer.confirm_completion_for_test(window, cx);
    });
    h.park();
    assert_eq!(h.draft_text(), "/compact ");
    assert!(h.bounds("composer-completion-popup").is_none());

    // 2. `@` file fuzzy search & chip insertion.
    h.set_draft("inspect @alp");
    wait_until(h.visual_cx, 80, 15, |vcx| {
        composer.read_with(vcx, |c, _| c.completion_item_count()) > 0
    })
    .await;
    assert!(h.bounds("composer-completion-popup").is_some());

    composer.update_in(h.visual_cx, |composer, window, cx| {
        composer.confirm_completion_for_test(window, cx);
    });
    h.park();
    assert_eq!(h.draft_text(), "inspect @src/alpha.rs ");
    assert!(
        h.bounds("composer-completion-popup").is_none(),
        "confirming @mention must keep inline path without reopening completion popup"
    );
    assert!(h.bounds("composer-ref-chip:0").is_some());

    let refs = composer.read_with(h.visual_cx, |c, _| c.references().to_vec());
    assert_eq!(refs.len(), 1);
    assert_eq!(refs[0].relative_path, "src/alpha.rs");

    // 3. Image attachment via file drop/picker + thumbnail removal + direct BlobStore attachment.
    composer.update(h.visual_cx, |composer, cx| {
        composer.attach_paths_for_test(vec![project_dir.path().join("shot.png")], cx);
    });
    wait_until(h.visual_cx, 80, 15, |vcx| {
        composer.read_with(vcx, |c, _| c.attachments_len()) == 1
    })
    .await;
    assert_eq!(
        composer.read_with(h.visual_cx, |c, _| c.attachments_len()),
        1
    );

    // Clicking the draft thumbnail must open the image lightbox preview.
    h.click_no_park("composer-att-thumb:0");
    let lightbox = h.view.update(h.visual_cx, |v, cx| v.image_lightbox(cx));
    wait_until(h.visual_cx, 60, 10, |vcx| {
        lightbox.read_with(vcx, |lb, _| lb.is_ready())
    })
    .await;
    assert!(
        h.bounds("image-lightbox-dialog").is_some(),
        "clicking composer attachment thumbnail must open lightbox"
    );
    assert_eq!(lightbox.read_with(h.visual_cx, |lb, _| lb.image_count()), 1);

    let overlays = h.overlays();
    h.visual_cx.simulate_keystrokes("escape");
    wait_until(h.visual_cx, 30, 20, |vcx| {
        !overlays.read_with(vcx, |o, _| o.is_image_lightbox_mounted())
    })
    .await;

    h.click("composer-remove-att:0");
    assert_eq!(
        composer.read_with(h.visual_cx, |c, _| c.attachments_len()),
        0
    );
    assert!(
        !overlays.read_with(h.visual_cx, |o, _| o.is_image_lightbox_open()),
        "clicking remove button must not reopen lightbox"
    );

    // Re-attach PNG bytes directly and submit the prompt.
    composer.update_in(h.visual_cx, |composer, window, cx| {
        composer.attach_image_for_test(TINY_PNG.to_vec(), "image/png", cx);
        composer.submit_current(window, cx);
    });
    wait_until(h.visual_cx, 120, 15, |_| !captured.lock().is_empty()).await;

    let submissions = captured.lock().clone();
    assert_eq!(submissions.len(), 1);
    assert_eq!(submissions[0].text, "inspect @src/alpha.rs");
    assert_eq!(submissions[0].images.len(), 1);
    assert_eq!(submissions[0].images[0].media_type, "image/png");
    assert!(!submissions[0].images[0].base64_data.is_empty());
    assert_eq!(submissions[0].references.len(), 1);
    assert_eq!(submissions[0].references[0].relative_path, "src/alpha.rs");

    // Draft and attachment strip must be cleared after submit.
    assert_eq!(
        composer.read_with(h.visual_cx, |c, _| c.attachments_len()),
        0
    );
    assert!(composer.read_with(h.visual_cx, |c, _| c.references().is_empty()));
}

#[gpui::test]
async fn composer_builtin_slash_commands_reset_fork_resume_and_tab_complete(
    cx: &mut TestAppContext,
) {
    let project_dir = TempDir::new().expect("project dir");
    let mut h = AppTestHarness::builder().raw().mount_ready(cx).await;
    let store = h.store();
    let overlays = h.overlays();

    let (ws, first_chat) = h.create_workspace_and_chat(
        project_dir.path(),
        Some("SlashWorkspace"),
        None,
        Some("Original Thread"),
    );
    let second_chat = h.create_chat(&ws.id, None, Some("Pinned Sibling"));

    // Focus back on `first_chat` so it sits at index 1 in the sidebar list.
    h.select_chat(&first_chat.chat_id);
    let composer = h.composer();

    // 1. Blank session with zero agent commands shows built-in commands with Built-in badges.
    h.set_draft("/");
    assert!(h.bounds("composer-completion-popup").is_some());
    assert_eq!(
        composer.read_with(h.visual_cx, |c, _| c.completion_item_count()),
        7
    );

    for cmd in ["new", "clear", "fork", "resume", "import", "btw", "side"] {
        assert!(
            h.bounds(&format!("completion-builtin-badge:{cmd}"))
                .is_some()
        );
    }

    // 2. Arrow down from `/new` to `/clear` and press Tab to complete text without executing.
    composer.update_in(h.visual_cx, |composer, window, cx| {
        composer.move_completion_for_test(1, cx);
        composer.complete_completion_for_test(window, cx);
    });
    h.park();
    assert_eq!(h.draft_text(), "/clear");
    assert_eq!(h.active_chat_id(), Some(first_chat.chat_id.clone()));

    // 3. Resetting an empty chat with `/new` deletes the empty row and replaces it in place.
    h.submit_prompt("/new");
    h.park();

    let after_empty_reset_id = h.active_chat_id().expect("active chat after empty /new");
    assert_ne!(after_empty_reset_id, first_chat.chat_id);
    let chat_ids_after_empty: Vec<ChatId> = store.read_with(h.visual_cx, |s, _| {
        s.chats().iter().map(|c| c.chat_id.clone()).collect()
    });

    assert_eq!(
        chat_ids_after_empty,
        vec![second_chat.chat_id.clone(), after_empty_reset_id.clone()],
        "reset must replace the conversation in place without shifting sidebar tab order"
    );

    let history_after_empty = h
        .runtime
        .list_workspace_chat_history(&ws.id)
        .await
        .expect("workspace history");

    assert!(
        !history_after_empty
            .iter()
            .any(|record| record.chat_id == first_chat.chat_id),
        "resetting an empty conversation must delete it instead of cluttering history"
    );

    // 4. Persist a transcript turn, configure pending options & expired prompt cache, then run
    //    `/clear`: must bypass cache expiry confirmation, inherit options, and close old chat.
    let provider_id = store.read_with(h.visual_cx, |s, _| {
        s.chats()
            .iter()
            .find(|c| c.chat_id == after_empty_reset_id)
            .expect("active chat")
            .provider_id
            .clone()
    });

    let save_ttl_task = store.update(h.visual_cx, |store, cx| {
        let mut provider = store
            .provider_by_id(&provider_id)
            .expect("provider")
            .clone();
        provider.prompt_cache_ttl = Some(PromptCacheTtl::FiveMinutes);
        let task = store.save_provider(provider, cx);
        store
            .rename_chat(&after_empty_reset_id, Some("Important History"), cx)
            .expect("rename chat");

        task
    });
    save_ttl_task.await.expect("update ttl");

    h.runtime
        .queue_pending_mode(&after_empty_reset_id, "plan".to_string());

    h.runtime.queue_pending_config_option(
        &after_empty_reset_id,
        "model".to_string(),
        "claude-sonnet-4".to_string(),
    );

    h.runtime.queue_pending_config_option(
        &after_empty_reset_id,
        "thought_level".to_string(),
        "high".to_string(),
    );

    store.update(h.visual_cx, |store, _| {
        store.ensure_chat_persisted(&after_empty_reset_id);
    });

    h.runtime
        .seed_transcript_for_test(
            &after_empty_reset_id,
            vec![user_msg_at(
                "u-reset-1",
                1,
                "Keep this in history",
                now_ms(),
            )],
        )
        .await
        .expect("seed transcript");

    let expired_slots = ViewSlots {
        phase: ChatPhase::Ready,
        last_model_activity_at_ms: Some(now_ms().saturating_sub(10 * 60 * 1_000)),
        ..ViewSlots::default()
    };

    composer.update(h.visual_cx, |composer, cx| {
        composer.sync_session(
            ComposerSessionState::from_slots(
                Some(ws.clone()),
                provider_id.clone(),
                ProviderType::Claude,
                true,
                &expired_slots,
                false,
            )
            .with_chat_id(after_empty_reset_id.clone()),
            cx,
        );
    });

    h.park();
    assert!(composer.read_with(h.visual_cx, |c, _| {
        c.is_cache_expired_banner_visible_for_test()
    }));

    h.submit_prompt("/clear");
    h.park();
    assert!(
        !overlays.read_with(h.visual_cx, |o, _| o.is_confirm_open()),
        "/clear must bypass prompt cache expiry confirmation modal"
    );

    let after_clear_id = h.active_chat_id().expect("active chat after /clear");
    assert_ne!(after_clear_id, after_empty_reset_id);
    assert_eq!(h.draft_text(), "");

    let inherited_pending = h
        .runtime
        .pending_chat_options(&after_clear_id)
        .expect("inherited pending options after /clear");

    assert_eq!(inherited_pending.mode.as_deref(), Some("plan"));
    assert!(
        inherited_pending
            .config_options
            .iter()
            .any(|(id, val)| id == "model" && val == "claude-sonnet-4")
    );
    assert!(
        inherited_pending
            .config_options
            .iter()
            .any(|(id, val)| id == "thought_level" && val == "high")
    );

    let history = h
        .runtime
        .list_workspace_chat_history(&ws.id)
        .await
        .expect("workspace history after /clear");

    let closed_entry = history
        .iter()
        .find(|record| record.chat_id == after_empty_reset_id)
        .expect("non-empty cleared chat must be saved as Closed");
    assert_eq!(closed_entry.lifecycle, ChatLifecycle::Closed);

    // 5. `/resume` opens ResumeSessionDialog showing the closed conversation and restores it.
    h.submit_prompt("/resume");
    h.park();
    assert!(overlays.read_with(h.visual_cx, |o, _| o.is_resume_session_open()));
    assert!(h.bounds("resume-session-modal").is_some());

    let resume_dialog = h
        .view
        .update(h.visual_cx, |v, cx| v.resume_session_dialog(cx));
    resume_dialog.update_in(h.visual_cx, |dialog, window, cx| {
        dialog.set_query_for_test("Important History", window, cx);
    });

    assert!(
        pump_until(h.visual_cx, |vcx| {
            resume_dialog.read_with(vcx, |d, cx| d.visible_record_count(cx) == 1)
        })
        .await,
        "resume dialog should load closed conversation asynchronously"
    );
    assert_eq!(
        resume_dialog.read_with(h.visual_cx, |d, cx| d.visible_record_count(cx)),
        1
    );

    resume_dialog.update(h.visual_cx, |dialog, cx| dialog.activate_selected(cx));

    assert!(
        pump_until(h.visual_cx, |vcx| {
            store.read_with(vcx, |s, _| s.active_chat_id().cloned())
                == Some(after_empty_reset_id.clone())
        })
        .await,
        "activating resume entry should reopen closed conversation"
    );

    assert!(!overlays.read_with(h.visual_cx, |o, _| o.is_resume_session_open()));
    assert_eq!(h.active_chat_id(), Some(after_empty_reset_id.clone()));
    assert_eq!(
        store.read_with(h.visual_cx, |s, _| {
            s.chats()
                .iter()
                .map(|c| c.chat_id.clone())
                .collect::<Vec<_>>()
        }),
        vec![second_chat.chat_id.clone(), after_empty_reset_id.clone()],
        "/resume from an empty tab must replace that tab in place without creating an extra tab"
    );

    // 6. `/fork` branches the active conversation into a new tab.
    let count_before_fork = store.read_with(h.visual_cx, |s, _| s.chats().len());
    h.submit_prompt("/fork");

    assert!(
        pump_until(h.visual_cx, |vcx| {
            store.read_with(vcx, |s, _| s.chats().len() == count_before_fork + 1)
        })
        .await,
        "/fork should asynchronously branch active conversation into new tab"
    );

    let forked_id = h.active_chat_id().expect("forked active chat");
    assert_ne!(forked_id, after_empty_reset_id);
    assert_eq!(
        store.read_with(h.visual_cx, |s, _| s.chats().len()),
        count_before_fork + 1
    );
}

#[gpui::test]
async fn composer_clipboard_paste_images_files_limit_and_generation_guard(cx: &mut TestAppContext) {
    let project_dir = TempDir::new().expect("project dir");
    let png_a = project_dir.path().join("shot.png");
    let bmp_file = project_dir.path().join("capture.bmp");
    let svg_file = project_dir.path().join("diagram.svg");
    let rust_file = project_dir.path().join("notes.rs");
    let sub_dir = project_dir.path().join("docs_dir");

    fs::write(
        &png_a,
        make_solid_image(4, 4, [10, 20, 30, 255], RasterImageFormat::Png),
    )
    .unwrap();

    fs::write(
        &bmp_file,
        make_solid_image(4, 4, [40, 50, 60, 255], RasterImageFormat::Bmp),
    )
    .unwrap();

    fs::write(
        &svg_file,
        "<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>",
    )
    .unwrap();

    fs::write(&rust_file, "fn main() {}\n").unwrap();
    fs::create_dir(&sub_dir).unwrap();

    let mut h = AppTestHarness::builder().raw().mount_ready(cx).await;

    h.create_workspace_and_chat(
        project_dir.path(),
        Some("Paste Repo"),
        None,
        Some("Clipboard Paste Test"),
    );

    let composer = h.composer();

    let errors: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let errors_clone = Arc::clone(&errors);

    let _sub = h.visual_cx.update(|_window, cx| {
        cx.subscribe(&composer, move |_composer, event, _cx| {
            if let ComposerEvent::AttachmentError { title, .. } = event {
                errors_clone.lock().push(title.to_string());
            }
        })
    });

    composer.update_in(h.visual_cx, |composer, window, cx| {
        window.focus(&composer.input_focus_handle(cx), cx);
    });
    h.park();

    // 1. Pasting raw BMP screenshot bytes (Windows CF_DIB fallback) transcodes to PNG without error.
    let clipboard_bmp = make_solid_image(6, 6, [200, 100, 50, 255], RasterImageFormat::Bmp);

    h.visual_cx.write_to_clipboard(ClipboardItem {
        entries: vec![
            ClipboardEntry::String(ClipboardString::new("https://example.com/shot".to_string())),
            ClipboardEntry::Image(Image::from_bytes(ImageFormat::Bmp, clipboard_bmp)),
        ],
    });

    h.visual_cx.dispatch_action(EditPaste);

    assert!(
        pump_until(h.visual_cx, |vcx| {
            composer.read_with(vcx, |c, _| c.attachments_len()) == 1
        })
        .await,
        "BMP clipboard image must transcode and attach"
    );
    assert!(errors.lock().is_empty(), "BMP paste must not emit errors");
    assert_eq!(h.draft_text(), "");
    assert!(h.bounds("composer-att-thumb:0").is_some());

    // 2. Multi-entry clipboard (ExternalPaths + preview Image + String, like PixPin or Finder)
    //    must attach ExternalPaths exclusively without duplicating the preview or pasting text.
    let preview_bmp = make_solid_image(3, 3, [90, 80, 70, 255], RasterImageFormat::Bmp);

    h.visual_cx.write_to_clipboard(ClipboardItem {
        entries: vec![
            ClipboardEntry::String(ClipboardString::new("shot.png".to_string())),
            ClipboardEntry::Image(Image::from_bytes(ImageFormat::Bmp, preview_bmp)),
            ClipboardEntry::ExternalPaths(ExternalPaths(
                vec![
                    png_a.clone(),
                    bmp_file.clone(),
                    svg_file.clone(),
                    rust_file.clone(),
                    sub_dir.clone(),
                ]
                .into(),
            )),
        ],
    });

    h.visual_cx.dispatch_action(EditPaste);

    assert!(
        pump_until(h.visual_cx, |vcx| {
            composer.read_with(vcx, |c, _| c.attachments_len()) == 3
                && composer.read_with(vcx, |c, _| c.references().len()) == 3
        })
        .await,
        "ExternalPaths paste must attach raster images and file/dir references without duplicating preview"
    );
    assert!(errors.lock().is_empty(), "mixed file paste must not error");
    assert_eq!(h.draft_text(), "");
    assert!(h.bounds("composer-ref-chip:0").is_some());

    let refs = composer.read_with(h.visual_cx, |c, _| c.references().to_vec());

    assert!(
        refs.iter().any(
            |r| r.relative_path == "diagram.svg" && r.reference_type == FileReferenceType::File
        )
    );
    assert!(
        refs.iter()
            .any(|r| r.relative_path == "notes.rs" && r.reference_type == FileReferenceType::File)
    );
    assert!(
        refs.iter()
            .any(|r| r.relative_path == "docs_dir"
                && r.reference_type == FileReferenceType::Directory)
    );

    // 3. Plain text paste still inserts into the textarea normally.
    h.visual_cx.write_to_clipboard(ClipboardItem::new_string(
        "inspect pasted files".to_string(),
    ));
    h.visual_cx.dispatch_action(EditPaste);
    h.park();
    assert_eq!(h.draft_text(), "inspect pasted files");

    // 4. Exceeding the 5-image limit reports once while still attaching non-image files in the batch.
    let extra_file = project_dir.path().join("extra.rs");
    fs::write(&extra_file, "pub fn extra() {}\n").unwrap();
    let mut overflow_paths = Vec::new();

    for i in 0..4u8 {
        let p = project_dir.path().join(format!("extra_{i}.png"));

        fs::write(
            &p,
            make_solid_image(4, 4, [i * 50, 15, 25, 255], RasterImageFormat::Png),
        )
        .unwrap();

        overflow_paths.push(p);
    }

    overflow_paths.push(extra_file);

    h.visual_cx.write_to_clipboard(ClipboardItem {
        entries: vec![ClipboardEntry::ExternalPaths(ExternalPaths(
            overflow_paths.into(),
        ))],
    });

    h.visual_cx.dispatch_action(EditPaste);

    assert!(
        pump_until(h.visual_cx, |vcx| {
            composer.read_with(vcx, |c, _| c.attachments_len()) == 5
                && composer.read_with(vcx, |c, _| c.references().len()) == 4
        })
        .await,
        "batch paste must cap at 5 images and still attach trailing non-image files"
    );
    assert_eq!(
        errors.lock().len(),
        1,
        "overflow batch must emit the 5-image limit error once"
    );

    // 5. Clearing the draft while async attachment work is in flight discards stale results.
    let stale_img = project_dir.path().join("stale.png");
    let stale_rs = project_dir.path().join("stale.rs");

    fs::write(
        &stale_img,
        make_solid_image(4, 4, [11, 22, 33, 255], RasterImageFormat::Png),
    )
    .unwrap();

    fs::write(&stale_rs, "pub fn stale() {}\n").unwrap();

    composer.update_in(h.visual_cx, |composer, window, cx| {
        composer.clear_draft(window, cx);
        composer.attach_paths_for_test(vec![stale_img, stale_rs], cx);
        composer.clear_draft(window, cx);
    });

    settle_background(h.visual_cx, 20, 10).await;

    assert_eq!(
        composer.read_with(h.visual_cx, |c, _| c.attachments_len()),
        0,
        "stale async image from cleared draft must not attach"
    );
    assert!(
        composer.read_with(h.visual_cx, |c, _| c.references().is_empty()),
        "stale async file ref from cleared draft must not attach"
    );
}

#[gpui::test]
async fn live_composer_mouse_click_model_switch_updates_backend_and_turn_after_provider_switch(
    cx: &mut TestAppContext,
) {
    let project_dir = TempDir::new().expect("project dir");

    let seven_models: Vec<ConfigSelectOption> = (1..=7)
        .map(|i| {
            ConfigSelectOption::new(format!("model-{i}"), format!("Model {i}"))
                .with_description(format!("Description {i}"))
        })
        .collect();

    let current_model = Arc::new(Mutex::new("model-1".to_string()));
    let prompt_models = Arc::new(Mutex::new(Vec::new()));
    let spawn_envs = Arc::new(Mutex::new(Vec::new()));

    let cm_set = Arc::clone(&current_model);
    let cm_turn = Arc::clone(&current_model);
    let pm_turn = Arc::clone(&prompt_models);
    let se = Arc::clone(&spawn_envs);

    let (spawner, handle) = ScriptedAgentClient::builder()
        .external_chat_id("codex-thread-1")
        .config_options(vec![
            select_config_option("mode", "Mode", "auto", &[("auto", "Auto")]),
            ChatConfigOption::select("model", "Model", "model-1", seven_models),
            select_config_option(
                "thought_level",
                "Effort",
                "high",
                &[("low", "Low"), ("high", "High")],
            ),
        ])
        .on_set_config_option(move |config_id, value, options| {
            if config_id == "model" {
                *cm_set.lock() = value.clone();
            }

            if let Some(opt) = options.iter_mut().find(|opt| opt.id == config_id) {
                opt.current_value = value;
            }

            Ok(options.clone())
        })
        .default_turn(move |_sub| {
            pm_turn.lock().push(cm_turn.lock().clone());

            TurnScript::EmitAndFinish(
                Vec::new(),
                PromptOutcome {
                    stop_reason: PromptStopReason::EndTurn,
                    usage: None,
                },
            )
        })
        .build_spawner();

    let factory = fn_client_factory(move |request| {
        se.lock().push(request.env_overrides.clone());
        Ok(spawner())
    });

    let mut h = AppTestHarness::builder()
        .raw()
        .with_factory(factory)
        .mount_ready(cx)
        .await;
    let store = h.store();
    let composer = h.composer();

    // Configure Custom API endpoint & key on Codex, create chat on default Antigravity,
    // then switch the dormant chat to Codex before starting the harness.
    let (save_codex_task, chat_id) = store.update(h.visual_cx, |s, cx| {
        let mut codex = s
            .provider_by_id(&ProviderId::from("codex"))
            .cloned()
            .expect("codex provider");

        codex
            .options
            .set_custom_api(Some(ProviderApiConfig::with_plaintext_key(
                "https://gw.example/v1",
                "sk-gw-live",
            )));

        let save_task = s.save_provider(codex, cx);
        let ws = s
            .add_workspace(project_dir.path().to_string_lossy().into_owned(), None, cx)
            .expect("add workspace");
        let chat = s
            .create_chat(Some(ws.id), Some(ProviderId::from("antigravity")), None, cx)
            .expect("create chat");

        (save_task, chat.chat_id)
    });
    save_codex_task.await.expect("save codex");
    h.park();

    store.update(h.visual_cx, |s, cx| {
        s.switch_chat_provider(&chat_id, &ProviderId::from("codex"), cx)
            .expect("switch dormant chat to codex");
    });
    h.park();

    // Send Turn 1 to start the Codex harness.
    composer.update(h.visual_cx, |_c, cx| {
        cx.emit(ComposerEvent::SubmitPrompt {
            text: "turn 1".to_string(),
            attachments: Vec::new(),
            references: Vec::new(),
            steer: false,
        });
    });

    assert!(
        pump_until(h.visual_cx, |_| prompt_models.lock().len() == 1).await,
        "turn 1 must complete"
    );

    assert_eq!(prompt_models.lock().as_slice(), &["model-1".to_string()]);
    assert_eq!(
        spawn_envs
            .lock()
            .first()
            .and_then(|env| env.get("OPENAI_BASE_URL"))
            .map(String::as_str),
        Some("https://gw.example/v1"),
        "Custom API endpoint must resolve into OPENAI_BASE_URL for Codex"
    );
    assert_eq!(
        spawn_envs
            .lock()
            .first()
            .and_then(|env| env.get("OPENAI_API_KEY"))
            .map(String::as_str),
        Some("sk-gw-live"),
        "Custom API key must resolve into OPENAI_API_KEY for Codex"
    );

    // Open the live model picker (>5 models -> search bar + scrollable list + effort footer)
    // and mouse-click `model-2`.
    h.click("composer-model-select");
    assert!(h.bounds("composer-model-search").is_some());
    h.click_no_park("composer-model-opt:model-2");

    assert!(
        pump_until(h.visual_cx, |vcx| {
            composer.read_with(vcx, |c, _| {
                c.session_config_options()
                    .iter()
                    .find(|opt| opt.id == "model")
                    .map(|opt| opt.current_value.as_str())
                    == Some("model-2")
            })
        })
        .await,
        "mouse-clicking model-2 in live scrollable picker must update composer"
    );
    assert!(
        handle
            .recorded_config_calls()
            .iter()
            .any(|(id, val)| id == "model" && val == "model-2"),
        "backend client must receive set_config_option(model, model-2)"
    );

    // Send Turn 2 and verify the backend runs on model-2 (not old model-1).
    composer.update(h.visual_cx, |_c, cx| {
        cx.emit(ComposerEvent::SubmitPrompt {
            text: "turn 2".to_string(),
            attachments: Vec::new(),
            references: Vec::new(),
            steer: false,
        });
    });

    assert!(
        pump_until(h.visual_cx, |_| prompt_models.lock().len() == 2).await,
        "turn 2 must complete"
    );
    assert_eq!(
        prompt_models.lock().as_slice(),
        &["model-1".to_string(), "model-2".to_string()],
        "turn 2 must execute on the newly selected model-2"
    );
}

#[gpui::test]
async fn chat_single_click_restores_composer_focus_across_states(cx: &mut TestAppContext) {
    let mut h = AppTestHarness::builder().mount_ready(cx).await;

    let (_, chat) = h.create_workspace_and_chat(
        Path::new("/tmp/nmd-click-focus-matrix"),
        Some("ClickMatrix"),
        None,
        Some("Click Matrix"),
    );

    let composer_handle = h.view.read_with(h.visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_focus_handle(cx)
    });
    let root_handle = h.view.read_with(h.visual_cx, |v, cx| v.focus_handle(cx));
    let chat_view = h.active_chat_view();

    // Empty chat: MouseDown must not steal focus to MainView, and clicking while FindBar is open
    // must still return focus to composer.
    let viewport = h.visual_cx.update(|w, _| w.viewport_size());
    let empty_chat_pos = point(viewport.width * 0.65, viewport.height * 0.35);
    assert!(h.visual_cx.update(|w, _| composer_handle.is_focused(w)));
    h.visual_cx
        .simulate_mouse_down(empty_chat_pos, MouseButton::Left, Modifiers::none());
    h.park();

    assert!(
        h.visual_cx.update(|w, _| composer_handle.is_focused(w)),
        "MouseDown on empty chat must not steal focus from composer"
    );
    h.visual_cx
        .simulate_mouse_up(empty_chat_pos, MouseButton::Left, Modifiers::none());
    h.park();
    assert!(h.visual_cx.update(|w, _| composer_handle.is_focused(w)));

    // Populate with a user message and assistant message containing a fenced code block.
    let snapshot = ChatSnapshotBuilder::new(chat.chat_id.clone())
        .revision(1)
        .phase(ChatPhase::Ready)
        .title("Click Matrix")
        .items(vec![
            user_msg_at("cm-u1", 1, "Hello world", 1_750_000_000_000),
            assistant_msg_at(
                "cm-a1",
                1,
                "Plain reply paragraph.\n\n```rust\nfn main() {}\n```",
                false,
                1_750_000_001_000,
            ),
        ])
        .build();
    chat_view.update(h.visual_cx, |pane, cx| pane.apply_snapshot(snapshot, cx));
    h.park();

    let reply_bounds = chat_view
        .read_with(h.visual_cx, |pane, _| pane.segment_bounds(1, 0))
        .expect("reply bounds");

    // Case 1: Focus on root, plain single click on text WITH frame render between mouse down & up.
    h.visual_cx
        .update(|window, cx| window.focus(&root_handle, cx));
    h.park();
    assert!(!h.visual_cx.update(|w, _| composer_handle.is_focused(w)));

    h.visual_cx
        .simulate_mouse_down(reply_bounds.center(), MouseButton::Left, Modifiers::none());
    h.park();
    h.visual_cx
        .simulate_mouse_up(reply_bounds.center(), MouseButton::Left, Modifiers::none());
    h.park();
    assert!(
        h.visual_cx.update(|w, _| composer_handle.is_focused(w)),
        "Case 1: single click on message text with frame between down/up must focus composer"
    );

    // Case 2: Single click on empty space while composer is ALREADY focused must not bounce focus
    // onto ChatView or bust Topbar/Sidebar/StatusBar PaneSlot caches.
    let empty_pos = point(viewport.width * 0.85, viewport.height * 0.20);
    h.move_mouse(empty_pos);

    let view = h.view.clone();

    let read_shell_counts = |vcx: &mut VisualTestContext| {
        view.read_with(vcx, |v, cx| {
            (
                v.topbar_render_count(cx),
                v.sidebar_render_count(cx),
                v.workspace_view()
                    .read(cx)
                    .status_bar()
                    .read(cx)
                    .render_count(),
            )
        })
    };
    let (topbar_before, sidebar_before, status_before) = read_shell_counts(h.visual_cx);

    h.visual_cx
        .simulate_mouse_down(empty_pos, MouseButton::Left, Modifiers::none());
    h.park();
    assert!(
        h.visual_cx.update(|w, _| composer_handle.is_focused(w)),
        "Case 2: MouseDown in chat must not steal focus from composer"
    );
    h.visual_cx
        .simulate_mouse_up(empty_pos, MouseButton::Left, Modifiers::none());
    h.park();
    assert!(h.visual_cx.update(|w, _| composer_handle.is_focused(w)));

    let (topbar_after, sidebar_after, status_after) = read_shell_counts(h.visual_cx);

    assert_eq!(
        topbar_after, topbar_before,
        "chat click must keep TopbarView cached"
    );
    assert_eq!(
        sidebar_after, sidebar_before,
        "chat click must keep SidebarView cached"
    );
    assert_eq!(
        status_after, status_before,
        "chat click must keep StatusBar cached"
    );

    // Case 3: MouseDown inside chat + MouseUp outside chat must not trap focus on ChatView.
    h.visual_cx
        .simulate_mouse_down(empty_pos, MouseButton::Left, Modifiers::none());
    h.park();

    h.visual_cx.simulate_mouse_up(
        point(px(10.0), px(10.0)),
        MouseButton::Left,
        Modifiers::none(),
    );

    h.park();

    assert!(
        !h.visual_cx
            .update(|w, cx| chat_view.read(cx).focus_handle(cx).is_focused(w)),
        "Case 3: MouseDown inside chat + MouseUp outside must not trap focus on ChatView"
    );
    assert!(
        h.visual_cx.update(|w, _| composer_handle.is_focused(w)),
        "Case 3: composer focus must remain intact when mouse-down in chat is released outside"
    );

    // Case 4: Clicking code block copy button restores focus to composer even when focus was away.
    h.visual_cx
        .update(|window, cx| window.focus(&root_handle, cx));
    h.park();
    assert!(!h.visual_cx.update(|w, _| composer_handle.is_focused(w)));
    h.click("assistant-cm-a1-code-1-copy");
    assert!(
        h.visual_cx.update(|w, _| composer_handle.is_focused(w)),
        "Case 4: clicking code block copy button must return focus to composer"
    );

    // Case 5: Single click in chat while FindBar is open must return focus to composer and accept
    // typing, while clicking inside FindBar must not bounce focus back to composer.
    let mod_prefix = h.mod_prefix();
    h.keystrokes(&format!("{mod_prefix}-f"));
    assert!(chat_view.read_with(h.visual_cx, |p, _| p.is_find_open()));
    assert!(!h.visual_cx.update(|w, _| composer_handle.is_focused(w)));

    let chat_viewport = h
        .bounds(&format!("chat-view:{}", chat.chat_id.as_str()))
        .expect("non-empty chat viewport bounds");
    let find_bounds = h
        .bounds(&format!("chat-find-bar:{}", chat.chat_id.as_str()))
        .expect("non-empty chat FindBar bounds");

    assert!(
        find_bounds.top() >= chat_viewport.top()
            && find_bounds.bottom() <= chat_viewport.bottom()
            && find_bounds.left() >= chat_viewport.left()
            && find_bounds.right() <= chat_viewport.right(),
        "Case 5: FindBar ({find_bounds:?}) must be visible inside non-empty ChatView ({chat_viewport:?})"
    );

    h.click_point(find_bounds.center());
    assert!(
        !h.visual_cx.update(|w, _| composer_handle.is_focused(w)),
        "Case 5: clicking inside FindBar must not bounce focus back to composer"
    );

    h.click_point(reply_bounds.center());
    assert!(
        h.visual_cx.update(|w, _| composer_handle.is_focused(w)),
        "Case 5: single clicking chat while FindBar is open must return focus to composer"
    );
    assert!(
        chat_view.read_with(h.visual_cx, |p, _| p.is_find_open()),
        "Case 5: single clicking chat should keep FindBar open while returning focus to composer"
    );

    h.keystrokes("x");

    assert_eq!(
        h.draft_text(),
        "x",
        "Case 5: keystrokes after clicking chat with FindBar open must enter composer"
    );

    // Case 6: Clicking blank composer gutter/card area outside TextAreaView focuses composer
    // instead of bouncing focus to MainView.
    let send_bounds = h
        .bounds("composer-send-btn")
        .expect("composer-send-btn bounds");
    h.visual_cx
        .update(|window, cx| window.focus(&root_handle, cx));
    h.park();
    assert!(!h.visual_cx.update(|w, _| composer_handle.is_focused(w)));

    h.click_point(point(
        send_bounds.right() + px(14.0),
        send_bounds.center().y,
    ));
    assert!(
        h.visual_cx.update(|w, _| composer_handle.is_focused(w)),
        "Case 6: clicking composer padding/gutter must focus composer input"
    );

    // Case 7: Drag-selecting text and releasing outside ChatView still keeps ChatView focused.
    let drag_start = point(reply_bounds.left() + px(2.0), reply_bounds.center().y);
    let drag_end = point(reply_bounds.right() - px(2.0), reply_bounds.center().y);
    h.visual_cx
        .simulate_mouse_down(drag_start, MouseButton::Left, Modifiers::none());
    h.visual_cx
        .simulate_mouse_move(drag_end, Some(MouseButton::Left), Modifiers::none());

    h.visual_cx.simulate_mouse_up(
        point(px(10.0), px(10.0)),
        MouseButton::Left,
        Modifiers::none(),
    );

    h.park();

    assert!(
        h.visual_cx
            .update(|w, cx| chat_view.read(cx).focus_handle(cx).is_focused(w)),
        "Case 7: completing a text drag-selection outside ChatView bounds must keep ChatView focused"
    );
}

#[gpui::test]
async fn composer_persists_and_restores_multi_tab_drafts_with_media_and_refs_across_restart(
    cx: &mut TestAppContext,
) {
    let ws_dir = TempDir::new().expect("workspace dir");

    let file_ref = FileReference {
        relative_path: "src/auth.rs".to_string(),
        absolute_path: ws_dir
            .path()
            .join("src/auth.rs")
            .to_string_lossy()
            .to_string(),
        reference_type: FileReferenceType::File,
    };

    let (temp_dir, chat_a_id, chat_b_id) = {
        let mut h = AppTestHarness::builder().disk_db().mount_ready(cx).await;

        let (chat_a, chat_b) = h.update_store(|store, cx| {
            let ws = store
                .add_workspace(
                    ws_dir.path().to_string_lossy().to_string(),
                    Some("DraftPersist".to_string()),
                    cx,
                )
                .expect("add workspace");

            let a = store
                .create_chat(Some(ws.id.clone()), None, Some("Tab A".to_string()), cx)
                .expect("create chat A");
            let b = store
                .create_chat(Some(ws.id.clone()), None, Some("Tab B".to_string()), cx)
                .expect("create chat B");
            store.select_chat(&a.chat_id, cx);

            (a, b)
        });

        h.park();

        let rev_before = h.read_store(|s, _| {
            (
                s.data_revision(),
                s.settings_revision(),
                s.chats_catalog_revision(),
                s.feed_revision(),
            )
        });

        let composer = h.composer();

        composer.update_in(h.visual_cx, |composer, window, cx| {
            composer.set_draft_text("Refactor auth pipeline", window, cx);
            composer.attach_image_for_test(TINY_PNG.to_vec(), "image/png", cx);
            composer.add_file_reference(file_ref.clone(), Some(window), cx);
        });

        h.park();

        // Persisting drafts must never bump AppState UI revisions (zero extra redraws while typing).
        let rev_after = h.read_store(|s, _| {
            (
                s.data_revision(),
                s.settings_revision(),
                s.chats_catalog_revision(),
                s.feed_revision(),
            )
        });

        assert_eq!(
            rev_before, rev_after,
            "saving composer drafts must not bump AppState revision counters"
        );

        // Switch to Tab B (flushing Tab A immediately) and type a fresh draft without waiting for debounce.
        h.select_chat(&chat_b.chat_id);
        composer.update_in(h.visual_cx, |composer, window, cx| {
            composer.set_draft_text("Follow up on benchmarks", window, cx);
        });

        let dir = h.shutdown_for_restart().await;
        (dir, chat_a.chat_id, chat_b.chat_id)
    };

    // Verify blob GC protection before remounting, then reopen the harness from disk.
    let bg = cx.background_executor.clone();

    {
        let probe = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("reopen disk bridge");
        let prune_before = probe
            .prune_orphan_blobs(&bg)
            .await
            .expect("prune blobs with active draft");
        assert_eq!(
            prune_before.pruned_count, 0,
            "draft image blob must be protected by transcript_media_refs across restarts"
        );
    }

    let mut h = AppTestHarness::builder()
        .reopen_dir(temp_dir)
        .mount_ready(cx)
        .await;
    let composer = h.composer();

    // Active Tab B's draft is restored immediately on startup.
    assert_eq!(h.active_chat_id(), Some(chat_b_id.clone()));
    assert_eq!(h.draft_text(), "Follow up on benchmarks");

    // Switching to Tab A restores its text, image attachment, and @ file reference.
    h.select_chat(&chat_a_id);
    assert_eq!(h.draft_text(), "Refactor auth pipeline");
    assert_eq!(
        composer.read_with(h.visual_cx, |c, _| c.attachments_len()),
        1
    );
    assert_eq!(
        composer.read_with(h.visual_cx, |c, _| c.references().to_vec()),
        vec![file_ref]
    );

    // Manually clearing Tab B removes its persisted draft immediately.
    h.select_chat(&chat_b_id);
    h.set_draft("");
    h.runtime.flush_db().await;
    let b_check = chat_b_id.clone();

    assert!(
        h.runtime
            .db()
            .read(move |db| db.get_draft(&b_check))
            .await
            .expect("query cleared draft")
            .is_none(),
        "manually clearing composer input must delete the persisted draft"
    );

    // Deleting Tab A removes its draft row and releases its blob reference for pruning.
    h.update_store(|store, cx| store.delete_chat(&chat_a_id, cx).expect("delete chat A"));
    h.park();
    h.runtime.flush_db().await;
    let a_check = chat_a_id.clone();

    assert!(
        h.runtime
            .db()
            .read(move |db| db.get_draft(&a_check))
            .await
            .expect("query deleted chat draft")
            .is_none(),
        "deleting a chat must delete its persisted draft"
    );

    let prune_after = h
        .runtime
        .prune_orphan_blobs(&bg)
        .await
        .expect("prune blobs after chat deletion");

    assert_eq!(
        prune_after.pruned_count, 1,
        "deleting a chat with an unsent image draft must release the image blob for GC"
    );
}

#[gpui::test]
async fn slash_new_clear_and_model_picker_switch_do_not_reenter_entities(cx: &mut TestAppContext) {
    let project_dir = TempDir::new().expect("project dir");
    let mut h = AppTestHarness::builder().raw().mount_ready(cx).await;
    let store = h.store();

    let (ws, initial_chat) = h.create_workspace_and_chat(
        project_dir.path(),
        Some("ReentrancyWs"),
        None,
        Some("Initial Thread"),
    );

    // 1. `/new` and `/clear` execute inside `WorkspaceView::handle_composer_event` and must not
    //    re-entrantly update `WorkspaceView`.
    h.submit_prompt("/new");
    h.park();

    let after_new = h.active_chat_id().expect("active chat after /new");
    assert_ne!(after_new, initial_chat.chat_id);
    assert_eq!(h.draft_text(), "");

    h.submit_prompt("/clear");
    h.park();

    let after_clear = h.active_chat_id().expect("active chat after /clear");
    assert_ne!(after_clear, after_new);
    assert_eq!(h.draft_text(), "");

    // 2. Opening `ModelOptionsPicker` while `ComposerView`'s provider dropdown is registered in
    //    `ActiveTransientOverlay` must dismiss only `ComposerView`'s dropdown presence without
    //    re-entrantly updating `ModelOptionsPicker`.
    let composer = h.composer();
    let provider_id = store.read_with(h.visual_cx, |s, _| {
        s.providers().first().expect("provider").id.clone()
    });

    let slots = ViewSlots {
        phase: ChatPhase::Ready,
        config_options: vec![ChatConfigOption::select(
            "model",
            "Model",
            "claude-sonnet-4",
            vec![ConfigSelectOption {
                value: "claude-sonnet-4".to_string(),
                name: "Claude Sonnet 4".to_string(),
                description: None,
                is_custom: None,
                is_favorite: Some(true),
                is_elevated_permission: false,
            }],
        )],
        ..ViewSlots::default()
    };

    composer.update(h.visual_cx, |composer, cx| {
        composer.sync_session(
            ComposerSessionState::from_slots(
                Some(ws.clone()),
                provider_id,
                ProviderType::Claude,
                false,
                &slots,
                false,
            ),
            cx,
        );
    });

    h.park();

    composer.update_in(h.visual_cx, |composer, window, cx| {
        composer.open_provider_dropdown_for_test(window, cx);
    });
    h.park();
    assert!(composer.read_with(h.visual_cx, |c, _| c.is_provider_dropdown_open_for_test()));

    let picker = composer.read_with(h.visual_cx, |c, _| c.model_picker().clone());
    picker.update_in(h.visual_cx, |picker, window, cx| {
        assert!(picker.toggle_open(window, cx));
    });
    h.park();

    assert!(picker.read_with(h.visual_cx, |p, _| p.is_open()));
    assert!(!composer.read_with(h.visual_cx, |c, _| c.is_provider_dropdown_open_for_test()));
}
