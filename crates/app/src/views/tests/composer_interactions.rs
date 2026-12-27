use std::fs;
use std::io::Cursor;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    ClipboardEntry, ClipboardItem, ClipboardString, ExternalPaths, Focusable, Image, ImageFormat,
    Modifiers, MouseButton, TestAppContext, VisualTestContext, point, px,
};
use image::{ImageBuffer, ImageFormat as RasterImageFormat, Rgba};
use nmd_base::id::{ChatId, ExternalChatId, ProviderId, WorkspaceId};
use nmd_chat::agent_client::{
    BoxFuture, ChatSessionStart, ClientEvent, PromptOutcome, PromptStopReason, PromptSubmission,
    SharedAgentClient, TranscriptEvent,
};
use nmd_chat::error::ChatError;
use nmd_chat::test_support::{
    ScriptedAgentClient, ScriptedAgentFactoryExt, TestAgentClient, TurnScript, fn_client_factory,
};
use nmd_protocol::chat::{
    ChatConfigOption, ChatPatch, ChatPhase, ChatSessionStats, ConfigSelectOption,
    ContextComposition, ContextSegment, ContextUsage, ContextUsageScope, FileReference,
    FileReferenceType, ScopedTokenUsage, SlashCommand, TokenUsageBreakdown, ViewOp, ViewSlotPatch,
    ViewSlots,
};
use nmd_protocol::fixtures::{
    ChatSnapshotBuilder, assistant_msg_at, select_config_option, user_msg_at,
};
use nmd_protocol::provider::ProviderType;
use nmd_protocol::workspace::ChatLifecycle;
use nmd_storage::mcp::McpServerConfig;
use nmd_storage::preferences::AppPreferencesPatch;
use nmd_storage::provider::{PromptCacheTtl, ProviderApiConfig};
use nmd_ui::EditPaste;
use parking_lot::Mutex;
use tempfile::TempDir;
use tokio::sync::{mpsc, oneshot};

use super::super::test_support::{
    AppTestHarness, init_test_app, mount_main_view, pump_until, settle_background,
    test_chat_record, test_workspace_config, wait_for_runtime, wait_until,
};
use super::helpers::{TINY_PNG, mock_capture_factory};
use crate::app_runtime::{AppRuntime, now_ms};
use crate::app_state::ActiveSurface;
use crate::views::composer_view::{ComposerEvent, ComposerSessionState, filter_model_options};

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
async fn composer_toolbar_positions_mode_left_and_model_with_effort_radio_group_right(
    cx: &mut TestAppContext,
) {
    let mut h = AppTestHarness::builder().raw().mount_ready(cx).await;
    let root = h.temp_dir.path().to_path_buf();
    let (ws, _) = h.create_workspace_and_chat(&root, Some("ToolbarTest"), None, Some("Selectors"));
    let composer = h.composer();

    let config_events = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let events_sink = Arc::clone(&config_events);

    h.visual_cx.update(|_window, cx| {
        cx.subscribe(&composer, move |_composer, event: &ComposerEvent, _cx| {
            if let ComposerEvent::SetConfigOption { config_id, value } = event {
                events_sink.lock().push((config_id.clone(), value.clone()));
            }
        })
        .detach();
    });

    let mode_option = select_config_option(
        "mode",
        "Mode",
        "default",
        &[("default", "Default"), ("auto", "Auto")],
    );

    let model_option = ChatConfigOption::select(
        "model",
        "Model",
        "gemini-4",
        vec![
            ConfigSelectOption::new("gemini-4", "Gemini 4 Neon")
                .with_description("Flagship reasoning model"),
            ConfigSelectOption::new("gemini-4-flash", "Gemini 4 Flash")
                .with_description("Fast iteration model"),
        ],
    );

    let effort_option = select_config_option(
        "thought_level",
        "Reasoning",
        "medium",
        &[("low", "Low"), ("medium", "Medium"), ("high", "High")],
    );

    let base_slots = ViewSlots {
        phase: ChatPhase::Ready,
        config_options: vec![mode_option.clone(), model_option.clone(), effort_option],
        usage: Some(ContextUsage::new(24_000, 1_000_000)),
        ..ViewSlots::default()
    };

    let provider_id = ProviderId::from("antigravity");

    composer.update(h.visual_cx, |composer, cx| {
        composer.sync_session(
            ComposerSessionState::from_slots(
                Some(ws.clone()),
                provider_id.clone(),
                ProviderType::Antigravity,
                true,
                &base_slots,
                false,
            ),
            cx,
        );
    });

    h.park();

    // Verify toolbar order: mode on left, model on right immediately left of context usage ring,
    // and no standalone effort dropdown in the toolbar.
    let mode_bounds = h.bounds("composer-cfg-mode").expect("mode selector bounds");
    let model_bounds = h
        .bounds("composer-model-select")
        .expect("model selector bounds");
    let usage_bounds = h
        .bounds("composer-context-usage")
        .expect("context usage bounds");

    assert!(
        mode_bounds.origin.x < model_bounds.origin.x,
        "permission mode selector must sit left of model selector: mode={:?}, model={:?}",
        mode_bounds.origin.x,
        model_bounds.origin.x
    );
    assert!(
        model_bounds.right() <= usage_bounds.left() + px(2.0),
        "model selector must sit left of context usage indicator: model_right={:?}, usage_left={:?}",
        model_bounds.right(),
        usage_bounds.left()
    );
    assert!(
        h.bounds("composer-cfg-thought_level").is_none(),
        "standalone effort selector must be removed from the toolbar"
    );

    // Open model popover and verify model list + horizontal reasoning radio group in footer.
    h.click_point(model_bounds.center());
    assert!(h.bounds("composer-model-popover").is_some());
    assert!(h.bounds("composer-model-options-footer").is_some());
    assert!(
        h.bounds("segmented-pill:composer-extra-thought_level")
            .is_some(),
        "reasoning effort footer must render nmd_ui SegmentedControl with animated pill"
    );

    let low_bounds = h
        .bounds("segmented-item:composer-extra-thought_level:0")
        .expect("low effort segment bounds");
    let med_bounds = h
        .bounds("segmented-item:composer-extra-thought_level:1")
        .expect("medium effort segment bounds");
    let high_bounds = h
        .bounds("segmented-item:composer-extra-thought_level:2")
        .expect("high effort segment bounds");

    assert!(
        low_bounds.origin.x < med_bounds.origin.x && med_bounds.origin.x < high_bounds.origin.x,
        "reasoning effort radio group must be laid out horizontally"
    );
    assert!(
        (f32::from(low_bounds.origin.y) - f32::from(high_bounds.origin.y)).abs() < 2.0,
        "reasoning effort radio options must align on a single horizontal row"
    );

    // Clicking an effort radio emits SetConfigOption and keeps the popover open.
    h.click_point(high_bounds.center());
    assert_eq!(
        config_events.lock().as_slice(),
        &[("thought_level".to_string(), "high".to_string())]
    );
    assert!(
        h.bounds("composer-model-popover").is_some(),
        "selecting a reasoning effort option must keep the model popover open"
    );

    // Clicking a model option while extra options exist also keeps the popover open.
    h.click("composer-model-opt:gemini-4-flash");

    assert_eq!(
        config_events.lock().as_slice(),
        &[
            ("thought_level".to_string(), "high".to_string()),
            ("model".to_string(), "gemini-4-flash".to_string()),
        ]
    );
    assert!(
        h.bounds("composer-model-popover").is_some(),
        "selecting a model with footer options present keeps popover open"
    );

    // Without extra options, the footer disappears and clicking a model closes the popover.
    let no_effort_slots = ViewSlots {
        phase: ChatPhase::Ready,
        config_options: vec![mode_option, model_option],
        usage: base_slots.usage,
        ..ViewSlots::default()
    };

    composer.update(h.visual_cx, |composer, cx| {
        composer.sync_session(
            ComposerSessionState::from_slots(
                Some(ws),
                provider_id,
                ProviderType::Antigravity,
                true,
                &no_effort_slots,
                false,
            ),
            cx,
        );
    });

    h.park();

    assert!(
        h.bounds("composer-model-options-footer").is_none(),
        "footer must hide when no extra options are present"
    );
}

#[gpui::test]
async fn composer_supports_images_false_blocks_images_but_allows_file_references(
    cx: &mut TestAppContext,
) {
    let project_dir = TempDir::new().expect("project dir");
    fs::write(project_dir.path().join("shot.png"), TINY_PNG).expect("write png");
    fs::write(project_dir.path().join("notes.rs"), "pub fn note() {}\n").expect("write rs");

    let mut h = AppTestHarness::builder().raw().mount_ready(cx).await;
    let store = h.store();

    let (ws, _) = h.create_workspace_and_chat(
        project_dir.path(),
        Some("ImageCapTest"),
        None,
        Some("No Images Chat"),
    );

    let composer = h.composer();
    let provider_id = store.read_with(h.visual_cx, |s, _| {
        s.providers().first().expect("provider").id.clone()
    });

    let errors: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let errors_clone = Arc::clone(&errors);

    let _sub = h.visual_cx.update(|_window, cx| {
        cx.subscribe(&composer, move |_composer, event, _cx| {
            if let ComposerEvent::AttachmentError { title, .. } = event {
                errors_clone.lock().push(title.to_string());
            }
        })
    });

    let slots = ViewSlots {
        phase: ChatPhase::Ready,
        supports_images: Some(false),
        ..ViewSlots::default()
    };

    composer.update(h.visual_cx, |composer, cx| {
        composer.sync_session(
            ComposerSessionState::from_slots(
                Some(ws),
                provider_id,
                ProviderType::Acp,
                true,
                &slots,
                false,
            ),
            cx,
        );
    });

    h.park();

    // Direct clipboard / byte image attachment is rejected with AttachmentError.
    composer.update(h.visual_cx, |composer, cx| {
        composer.attach_image_for_test(TINY_PNG.to_vec(), "image/png", cx);
    });
    h.park();
    assert_eq!(
        composer.read_with(h.visual_cx, |c, _| c.attachments_len()),
        0
    );
    assert_eq!(errors.lock().len(), 1);

    // Dropping an image file + a regular source file blocks the image but attaches the file reference.
    composer.update(h.visual_cx, |composer, cx| {
        composer.attach_paths_for_test(
            vec![
                project_dir.path().join("shot.png"),
                project_dir.path().join("notes.rs"),
            ],
            cx,
        );
    });

    wait_until(h.visual_cx, 80, 15, |vcx| {
        composer.read_with(vcx, |c, _| !c.references().is_empty()) && errors.lock().len() >= 2
    })
    .await;

    assert_eq!(
        composer.read_with(h.visual_cx, |c, _| c.attachments_len()),
        0
    );
    assert_eq!(errors.lock().len(), 2);
    let refs = composer.read_with(h.visual_cx, |c, _| c.references().to_vec());
    assert_eq!(refs.len(), 1);
    assert_eq!(refs[0].relative_path, "notes.rs");
}

#[gpui::test]
async fn composer_model_picker_search_keyboard_nav_and_descriptions(cx: &mut TestAppContext) {
    let project_dir = TempDir::new().expect("project dir");
    let mut h = AppTestHarness::builder().raw().mount_ready(cx).await;
    let store = h.store();

    let (ws, _) = h.create_workspace_and_chat(
        project_dir.path(),
        Some("ModelPickerTest"),
        None,
        Some("Model Search"),
    );

    let composer = h.composer();
    let provider_id = store.read_with(h.visual_cx, |s, _| {
        s.providers().first().expect("provider").id.clone()
    });

    let config_events: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let config_events_clone = Arc::clone(&config_events);

    let _sub = h.visual_cx.update(|_window, cx| {
        cx.subscribe(&composer, move |_composer, event, _cx| {
            if let ComposerEvent::SetConfigOption { config_id, value } = event {
                config_events_clone
                    .lock()
                    .push((config_id.clone(), value.clone()));
            }
        })
    });

    let make_model =
        |value: &str, name: &str, desc: &str, fav: bool, custom: Option<bool>| ConfigSelectOption {
            value: value.to_string(),
            name: name.to_string(),
            description: Some(desc.to_string()),
            is_custom: custom,
            is_favorite: Some(fav),
            is_elevated_permission: false,
        };

    let seven_models = vec![
        make_model(
            "claude-opus-4",
            "Claude Opus 4",
            "Deep reasoning flagship",
            true,
            None,
        ),
        make_model(
            "claude-sonnet-4",
            "Claude Sonnet 4",
            "Balanced coding workhorse",
            true,
            None,
        ),
        make_model(
            "claude-haiku-4",
            "Claude Haiku 4",
            "Fast low-latency triage",
            false,
            None,
        ),
        make_model(
            "gpt-5-codex",
            "GPT-5 Codex",
            "Autonomous repo refactoring",
            false,
            None,
        ),
        make_model(
            "gemini-2-5-pro",
            "Gemini 2.5 Pro",
            "Long context analysis",
            false,
            None,
        ),
        make_model(
            "gemini-2-5-flash",
            "Gemini 2.5 Flash",
            "Speed-optimized edits",
            false,
            None,
        ),
        make_model(
            "custom-local-qwen",
            "Local Qwen Coder",
            "Offline quantized endpoint",
            false,
            Some(true),
        ),
    ];

    assert_eq!(
        filter_model_options(&seven_models, "offline qwen")
            .iter()
            .map(|opt| opt.value.as_str())
            .collect::<Vec<_>>(),
        vec!["custom-local-qwen"]
    );

    let slots = ViewSlots {
        phase: ChatPhase::Ready,
        config_options: vec![ChatConfigOption::select(
            "model",
            "Model",
            "claude-opus-4",
            seven_models.clone(),
        )],
        ..ViewSlots::default()
    };

    composer.update(h.visual_cx, |composer, cx| {
        composer.sync_session(
            ComposerSessionState::from_slots(
                Some(ws.clone()),
                provider_id.clone(),
                ProviderType::Claude,
                true,
                &slots,
                false,
            ),
            cx,
        );
    });

    h.park();

    h.click("composer-model-select");
    assert!(h.bounds("composer-model-popover").is_some());
    assert!(h.bounds("composer-model-search").is_some());
    assert!(
        h.bounds("composer-model-desc:claude-opus-4").is_some(),
        "model description must render inside picker rows"
    );

    // Multi-term filter matching name + description narrows visible list.
    composer.update(h.visual_cx, |composer, cx| {
        composer
            .model_picker()
            .update(cx, |picker, cx| picker.set_search_query("gemini flash", cx));
    });

    h.park();
    assert!(h.bounds("composer-model-opt:gemini-2-5-flash").is_some());
    assert!(h.bounds("composer-model-opt:claude-opus-4").is_none());

    // Unmatched query renders empty state.
    composer.update(h.visual_cx, |composer, cx| {
        composer.model_picker().update(cx, |picker, cx| {
            picker.set_search_query("nonexistent-xyz", cx)
        });
    });

    h.park();
    assert!(h.bounds("composer-model-search-empty").is_some());

    // Clear filter and use ArrowDown + Enter to pick the second model (Claude Sonnet 4).
    composer.update(h.visual_cx, |composer, cx| {
        composer
            .model_picker()
            .update(cx, |picker, cx| picker.set_search_query("", cx));
    });

    h.park();

    h.keystrokes("down");

    assert_eq!(
        composer.read_with(h.visual_cx, |c, cx| c
            .model_picker()
            .read(cx)
            .highlight_index()),
        1
    );

    h.keystrokes("enter");
    assert_eq!(
        config_events.lock().as_slice(),
        &[("model".to_string(), "claude-sonnet-4".to_string())]
    );
    assert!(!composer.read_with(h.visual_cx, |c, cx| c.model_picker().read(cx).is_open()));

    // With <= 5 models, search input stays hidden while keyboard Up/Down/Enter still works.
    let short_slots = ViewSlots {
        phase: ChatPhase::Ready,
        config_options: vec![ChatConfigOption::select(
            "model",
            "Model",
            "claude-opus-4",
            seven_models[..3].to_vec(),
        )],
        ..ViewSlots::default()
    };

    composer.update(h.visual_cx, |composer, cx| {
        composer.sync_session(
            ComposerSessionState::from_slots(
                Some(ws),
                provider_id,
                ProviderType::Claude,
                true,
                &short_slots,
                false,
            ),
            cx,
        );
    });

    h.park();

    h.click("composer-model-select");
    assert!(h.bounds("composer-model-popover").is_some());
    assert!(h.bounds("composer-model-search").is_none());
    h.keystrokes("down down enter");

    assert_eq!(
        config_events.lock().as_slice(),
        &[
            ("model".to_string(), "claude-sonnet-4".to_string()),
            ("model".to_string(), "claude-haiku-4".to_string()),
        ]
    );
    assert!(!composer.read_with(h.visual_cx, |c, cx| c.model_picker().read(cx).is_open()));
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
async fn resume_command_replaces_empty_tab_in_place_and_keeps_non_empty_tab(
    cx: &mut TestAppContext,
) {
    let project_dir = TempDir::new().expect("project dir");
    let mut h = AppTestHarness::builder().raw().mount_ready(cx).await;
    let store = h.store();

    let (ws, closed_first) = h.create_workspace_and_chat(
        project_dir.path(),
        Some("ResumeInPlace"),
        None,
        Some("Saved Middle Target"),
    );
    let closed_second = h.create_chat(&ws.id, None, Some("Second Saved History"));

    for (idx, chat) in [&closed_first, &closed_second].iter().enumerate() {
        let chat_id = chat.chat_id.clone();
        store.update(h.visual_cx, |store, _| {
            store.ensure_chat_persisted(&chat_id)
        });

        h.runtime
            .seed_transcript_for_test(
                &chat_id,
                vec![user_msg_at(
                    format!("u-hist-{idx}"),
                    1,
                    format!("Historical message {idx}"),
                    now_ms(),
                )],
            )
            .await
            .expect("seed historical transcript");

        store.update(h.visual_cx, |store, cx| {
            store
                .close_chat_tab(&chat_id, cx)
                .expect("close historical chat");
        });
    }

    // Create 3 open tabs: [tab_top, empty_mid, tab_bottom].
    let tab_bottom = h.create_chat(&ws.id, None, Some("Bottom Open Chat"));
    store.update(h.visual_cx, |store, _| {
        store.ensure_chat_persisted(&tab_bottom.chat_id);
    });
    let empty_mid = h.create_chat(&ws.id, None, None);
    let tab_top = h.create_chat(&ws.id, None, Some("Top Open Chat"));
    h.select_chat(&empty_mid.chat_id);

    assert_eq!(
        store.read_with(h.visual_cx, |s, _| {
            s.chats()
                .iter()
                .map(|c| c.chat_id.clone())
                .collect::<Vec<_>>()
        }),
        vec![
            tab_top.chat_id.clone(),
            empty_mid.chat_id.clone(),
            tab_bottom.chat_id.clone(),
        ]
    );

    let resume_dialog = h
        .view
        .update(h.visual_cx, |v, cx| v.resume_session_dialog(cx));

    // 1. `/resume` in empty middle tab replaces `empty_mid` at exact index 1 and deletes it from DB.
    h.submit_prompt("/resume");
    h.park();
    resume_dialog.update_in(h.visual_cx, |dialog, window, cx| {
        dialog.set_query_for_test("Saved Middle Target", window, cx);
    });

    assert!(
        pump_until(h.visual_cx, |vcx| {
            resume_dialog.read_with(vcx, |d, cx| d.visible_record_count(cx) == 1)
        })
        .await,
        "resume dialog must list Saved Middle Target"
    );

    resume_dialog.update(h.visual_cx, |dialog, cx| dialog.activate_selected(cx));

    assert!(
        pump_until(h.visual_cx, |vcx| {
            store.read_with(vcx, |s, _| s.active_chat_id().cloned())
                == Some(closed_first.chat_id.clone())
        })
        .await,
        "activating Saved Middle Target must open it"
    );

    assert_eq!(
        store.read_with(h.visual_cx, |s, _| {
            s.chats()
                .iter()
                .map(|c| c.chat_id.clone())
                .collect::<Vec<_>>()
        }),
        vec![
            tab_top.chat_id.clone(),
            closed_first.chat_id.clone(),
            tab_bottom.chat_id.clone(),
        ],
        "resumed chat must occupy the exact tab slot of the replaced empty chat"
    );

    let history_after_replace = h
        .runtime
        .list_workspace_chat_history(&ws.id)
        .await
        .expect("workspace history after in-place resume");

    assert!(
        !history_after_replace
            .iter()
            .any(|record| record.chat_id == empty_mid.chat_id),
        "replaced empty chat must not remain as a stray history entry in SQLite"
    );

    // 2. `/resume` from a non-empty chat (`closed_first`) opens `closed_second` in a NEW tab.
    h.submit_prompt("/resume");
    h.park();
    resume_dialog.update_in(h.visual_cx, |dialog, window, cx| {
        dialog.set_query_for_test("Second Saved History", window, cx);
    });

    assert!(
        pump_until(h.visual_cx, |vcx| {
            resume_dialog.read_with(vcx, |d, cx| d.visible_record_count(cx) == 1)
        })
        .await,
        "resume dialog must list Second Saved History"
    );

    resume_dialog.update(h.visual_cx, |dialog, cx| dialog.activate_selected(cx));

    assert!(
        pump_until(h.visual_cx, |vcx| {
            store.read_with(vcx, |s, _| s.active_chat_id().cloned())
                == Some(closed_second.chat_id.clone())
        })
        .await,
        "activating Second Saved History must open it"
    );
    assert_eq!(
        store.read_with(h.visual_cx, |s, _| s.chats().len()),
        4,
        "/resume from a non-empty chat must open a new tab instead of replacing the current tab"
    );
    assert!(
        store.read_with(h.visual_cx, |s, _| s.has_open_chat(&closed_first.chat_id)),
        "non-empty source chat must remain open"
    );

    // 3. `/resume` from a fresh empty tab targeting an ALREADY-OPEN chat switches to it
    //    and discards the empty tab instead of leaving it behind.
    let empty_for_existing = h.create_chat(&ws.id, None, None);
    assert_eq!(store.read_with(h.visual_cx, |s, _| s.chats().len()), 5);

    h.submit_prompt("/resume");
    h.park();
    resume_dialog.update_in(h.visual_cx, |dialog, window, cx| {
        dialog.set_query_for_test("Bottom Open Chat", window, cx);
    });

    assert!(
        pump_until(h.visual_cx, |vcx| {
            resume_dialog.read_with(vcx, |d, cx| d.visible_record_count(cx) == 1)
        })
        .await,
        "resume dialog must list Bottom Open Chat"
    );

    resume_dialog.update(h.visual_cx, |dialog, cx| dialog.activate_selected(cx));

    assert!(
        pump_until(h.visual_cx, |vcx| {
            store.read_with(vcx, |s, _| {
                s.active_chat_id().cloned() == Some(tab_bottom.chat_id.clone())
                    && !s.has_open_chat(&empty_for_existing.chat_id)
            })
        })
        .await,
        "resuming an already-open chat from an empty tab must switch to it and discard the empty tab"
    );
    assert_eq!(store.read_with(h.visual_cx, |s, _| s.chats().len()), 4);

    // 4. Selecting the empty tab itself in `/resume` must keep it open and active.
    let empty_self = h.create_chat(&ws.id, None, None);

    let self_task = store.update(h.visual_cx, |store, cx| {
        store.reopen_chat_from_history_replacing_empty(
            &empty_self.chat_id,
            Some(&empty_self.chat_id),
            cx,
        )
    });
    self_task.await.expect("self resume succeeds");

    assert_eq!(h.active_chat_id(), Some(empty_self.chat_id.clone()));
    assert!(store.read_with(h.visual_cx, |s, _| s.has_open_chat(&empty_self.chat_id)));
}

#[gpui::test]
async fn codex_skill_completion_slash_merge_toggle_and_prestart_cache(cx: &mut TestAppContext) {
    let project_dir = TempDir::new().expect("temp project dir");
    let mut h = AppTestHarness::builder().raw().mount_ready(cx).await;
    let store = h.store();

    let (ws, chat) = h.create_workspace_and_chat(
        project_dir.path(),
        Some("CodexSkillsWorkspace"),
        Some(ProviderId::from("codex")),
        Some("Codex Session"),
    );

    let chat_view = h.active_chat_view();
    let composer = h.composer();

    // Inject a command with argument_hint and a Codex skill into the active chat slots.
    chat_view.update(h.visual_cx, |pane, cx| {
        pane.apply_patches_batch(
            &[ChatPatch {
                chat_id: chat.chat_id.clone(),
                from_revision: 0,
                to_revision: 1,
                ops: vec![ViewOp::ReplaceSlot {
                    slot: ViewSlotPatch::Commands(vec![
                        SlashCommand::command("review", "Review current diff")
                            .with_argument_hint(Some("[branch]".to_string())),
                        SlashCommand::skill(
                            "review-pr",
                            "Review pull request",
                            Some("/skills/review-pr/SKILL.md".to_string()),
                        ),
                    ]),
                }],
            }],
            cx,
        );
    });

    h.park();

    // 1. Default (`codex_merge_skills_in_slash == false`): `/` hides Codex skills and shows hints.
    h.set_draft("/");
    assert!(
        h.bounds("completion-arg-hint:review").is_some(),
        "argument_hint should render next to /review"
    );
    assert!(
        h.bounds("completion-skill-badge:review-pr").is_none(),
        "Codex skills must stay hidden from / menu by default"
    );

    // 2. Native `$` trigger inline shows Codex skills and replaces `$rev` with `$review-pr `.
    h.set_draft("Please run $rev");
    assert!(
        h.bounds("completion-skill-badge:review-pr").is_some(),
        "inline $ trigger should show Codex skill row with Skill badge"
    );

    composer.update_in(h.visual_cx, |composer, window, cx| {
        composer.confirm_completion_for_test(window, cx);
    });
    h.park();
    assert_eq!(h.draft_text(), "Please run $review-pr ");
    assert!(h.bounds("composer-completion-popup").is_none());

    // Numeric currency and unmatched env-var names must not trap Enter with a skill popup.
    h.set_draft("Budget is $100");
    assert!(h.bounds("composer-completion-popup").is_none());
    h.set_draft("Check $UNKNOWN_VAR");
    assert!(h.bounds("composer-completion-popup").is_none());

    // 3. Toggling `codex_merge_skills_in_slash` live updates open `/` popup and inserts `$skill `.
    h.set_draft("/");
    assert!(h.bounds("completion-skill-badge:review-pr").is_none());

    store.update(h.visual_cx, |store, cx| {
        store.patch_preferences(
            AppPreferencesPatch {
                merge_provider_skills_in_slash: Some(true),
                ..AppPreferencesPatch::default()
            },
            cx,
        );
    });

    h.park();
    assert!(
        h.bounds("completion-skill-badge:review-pr").is_some(),
        "enabling merge toggle must immediately expose Codex skills in open / popup"
    );

    h.set_draft("/review-p");
    assert_eq!(
        composer.read_with(h.visual_cx, |c, _| c.completion_item_count()),
        1
    );
    composer.update_in(h.visual_cx, |composer, window, cx| {
        composer.confirm_completion_for_test(window, cx);
    });
    h.park();

    assert_eq!(
        h.draft_text(),
        "$review-pr ",
        "selecting a Codex skill from / menu must insert native $skill-name syntax"
    );

    // 4. Fresh prestart Codex tab in the same workspace inherits cached commands and skills.
    h.create_chat(
        &ws.id,
        Some(ProviderId::from("codex")),
        Some("Fresh Prestart Codex"),
    );

    h.set_draft("$");
    assert!(
        h.bounds("completion-skill-badge:review-pr").is_some(),
        "fresh prestart tab must expose cached workspace skills before starting agent"
    );
}

#[gpui::test]
async fn composer_isolates_draft_state_per_chat_tab_and_prunes_closed_tabs(
    cx: &mut TestAppContext,
) {
    let mut h = AppTestHarness::new(cx);
    let store = h.store();

    let (ws, chat_a) = h.create_workspace_and_chat(
        Path::new("/tmp/draft-iso-repo"),
        Some("DraftIso"),
        None,
        Some("Tab A"),
    );
    let chat_b = h.create_chat(&ws.id, None, Some("Tab B"));
    h.select_chat(&chat_a.chat_id);
    let composer = h.composer();

    // Populate Tab A with text, an image attachment, and a file reference.
    composer.update_in(h.visual_cx, |composer, window, cx| {
        composer.set_draft_text("Unsent draft for Tab A", window, cx);
        composer.attach_image_for_test(TINY_PNG.to_vec(), "image/png", cx);

        composer.add_file_reference(
            FileReference {
                relative_path: "src/main.rs".to_string(),
                absolute_path: "/tmp/draft-iso-repo/src/main.rs".to_string(),
                reference_type: FileReferenceType::File,
            },
            Some(window),
            cx,
        );
    });

    h.park();

    assert_eq!(h.draft_text(), "Unsent draft for Tab A");
    assert_eq!(
        composer.read_with(h.visual_cx, |c, _| c.attachments_len()),
        1
    );
    assert_eq!(
        composer.read_with(h.visual_cx, |c, _| c.references().len()),
        1
    );

    // Switching to Tab B must clear the visible composer instead of leaking Tab A's draft.
    h.select_chat(&chat_b.chat_id);
    assert_eq!(h.draft_text(), "");
    assert_eq!(
        composer.read_with(h.visual_cx, |c, _| c.attachments_len()),
        0
    );
    assert_eq!(
        composer.read_with(h.visual_cx, |c, _| c.references().len()),
        0
    );

    // Type an independent draft in Tab B and switch back to Tab A.
    h.set_draft("Tab B work in progress");
    h.select_chat(&chat_a.chat_id);
    assert_eq!(h.draft_text(), "Unsent draft for Tab A");
    assert_eq!(
        composer.read_with(h.visual_cx, |c, _| c.attachments_len()),
        1
    );
    assert_eq!(
        composer.read_with(h.visual_cx, |c, _| c.references().len()),
        1
    );

    // Switching back to Tab B restores Tab B's draft without attachments from Tab A.
    h.select_chat(&chat_b.chat_id);
    assert_eq!(h.draft_text(), "Tab B work in progress");
    assert_eq!(
        composer.read_with(h.visual_cx, |c, _| c.attachments_len()),
        0
    );
    assert_eq!(
        composer.read_with(h.visual_cx, |c, _| c.references().len()),
        0
    );

    // Hibernating and resuming Tab B preserves its unsent draft.
    store.update(h.visual_cx, |store, cx| {
        store.hibernate_chat(&chat_b.chat_id, cx);
    });
    h.park();
    assert_eq!(h.draft_text(), "");

    store.update(h.visual_cx, |store, cx| {
        store.resume_chat(&chat_b.chat_id, cx);
    });
    h.park();
    assert_eq!(h.draft_text(), "Tab B work in progress");

    // Creating a new tab starts empty while keeping Tab B's draft saved.
    let chat_c = h.create_chat(&ws.id, None, Some("Tab C"));
    assert_eq!(h.active_chat_id(), Some(chat_c.chat_id));
    assert_eq!(h.draft_text(), "");

    // Closing background Tab A immediately prunes its saved draft while keeping Tab B's draft.
    assert_eq!(
        composer.read_with(h.visual_cx, |c, _| c.saved_draft_count()),
        2
    );

    store.update(h.visual_cx, |store, cx| {
        store
            .close_chat_tab(&chat_a.chat_id, cx)
            .expect("close tab A");
    });

    h.park();
    assert_eq!(
        composer.read_with(h.visual_cx, |c, _| c.saved_draft_count()),
        1
    );

    // Closing Tab B as well leaves no stale saved drafts.
    store.update(h.visual_cx, |store, cx| {
        store
            .close_chat_tab(&chat_b.chat_id, cx)
            .expect("close tab B");
    });

    h.park();
    assert_eq!(
        composer.read_with(h.visual_cx, |c, _| c.saved_draft_count()),
        0
    );
}

#[gpui::test]
async fn composer_focuses_on_chat_click_and_tab_switch(cx: &mut TestAppContext) {
    let mut h = AppTestHarness::new(cx);
    let store = h.store();

    let (ws, chat_a) = h.create_workspace_and_chat(
        Path::new("/tmp/focus-flow-repo"),
        Some("FocusFlow"),
        None,
        Some("Tab A"),
    );
    let chat_b = h.create_chat(&ws.id, None, Some("Tab B"));

    let composer_handle = h.view.read_with(h.visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_focus_handle(cx)
    });
    let root_handle = h.view.read_with(h.visual_cx, |v, cx| v.focus_handle(cx));

    // 1. Creating and activating Tab B must focus the composer input.
    assert!(
        h.visual_cx
            .update(|window, _| composer_handle.is_focused(window)),
        "activating a new chat tab must focus the composer input"
    );

    // 2. Move focus away, then click inside empty chat content area -> focus returns to composer.
    h.visual_cx
        .update(|window, cx| window.focus(&root_handle, cx));
    h.park();
    assert!(
        !h.visual_cx
            .update(|window, _| composer_handle.is_focused(window))
    );
    let viewport = h.visual_cx.update(|window, _| window.viewport_size());
    h.click_point(point(viewport.width * 0.65, viewport.height * 0.35));

    assert!(
        h.visual_cx
            .update(|window, _| composer_handle.is_focused(window)),
        "clicking inside an empty chat view must focus the composer input"
    );

    // 3. Move focus away, then switch tabs to Tab A -> composer input receives focus.
    h.visual_cx
        .update(|window, cx| window.focus(&root_handle, cx));
    h.park();
    assert!(
        !h.visual_cx
            .update(|window, _| composer_handle.is_focused(window))
    );
    h.select_chat(&chat_a.chat_id);

    assert!(
        h.visual_cx
            .update(|window, _| composer_handle.is_focused(window)),
        "switching to another chat tab must focus the composer input"
    );

    // 4. Populate Tab A with transcript rows, drag-select text (ChatView keeps focus for Cmd/Ctrl+C),
    //    then single-click anywhere in the transcript -> focus returns to composer input.
    let chat_view = h.active_chat_view();

    let snapshot = ChatSnapshotBuilder::new(chat_a.chat_id.clone())
        .revision(1)
        .phase(ChatPhase::Ready)
        .title("Tab A")
        .items(vec![
            user_msg_at("focus-u1", 1, "Check focus behavior", 1_750_000_000_000),
            assistant_msg_at(
                "focus-a1",
                1,
                "Selectable reply line for verifying click focus.",
                false,
                1_750_000_001_000,
            ),
        ])
        .build();
    chat_view.update(h.visual_cx, |pane, cx| pane.apply_snapshot(snapshot, cx));
    h.park();

    let reply_bounds = chat_view
        .read_with(h.visual_cx, |pane, _| pane.segment_bounds(1, 0))
        .expect("reply segment bounds");
    h.drag(
        point(reply_bounds.left() + px(2.0), reply_bounds.center().y),
        point(reply_bounds.right() - px(2.0), reply_bounds.center().y),
    );

    let chat_focus_handle = chat_view.read_with(h.visual_cx, |pane, cx| pane.focus_handle(cx));

    assert!(
        h.visual_cx
            .update(|window, _| chat_focus_handle.is_focused(window)),
        "drag-selecting text must keep ChatView focused so copy shortcuts work"
    );

    // Single-clicking on the message clears selection and returns focus to composer.
    h.click_point(reply_bounds.center());

    assert!(
        h.visual_cx
            .update(|window, _| composer_handle.is_focused(window)),
        "single-clicking in the transcript area must return focus to composer input"
    );

    // 5. Hibernating Tab B, switching to it, and resuming it focuses composer input.
    store.update(h.visual_cx, |store, cx| {
        store.hibernate_chat(&chat_b.chat_id, cx);
        store.select_chat(&chat_b.chat_id, cx);
    });
    h.park();
    h.visual_cx
        .update(|window, cx| window.focus(&root_handle, cx));
    store.update(h.visual_cx, |store, cx| {
        store.resume_chat(&chat_b.chat_id, cx);
    });
    h.park();

    assert!(
        h.visual_cx
            .update(|window, _| composer_handle.is_focused(window)),
        "resuming a hibernated chat tab must focus the composer input"
    );
}

fn make_solid_image_bytes(
    width: u32,
    height: u32,
    rgba: [u8; 4],
    format: RasterImageFormat,
) -> Vec<u8> {
    let img = ImageBuffer::from_pixel(width, height, Rgba(rgba));
    let mut bytes = Vec::new();
    img.write_to(&mut Cursor::new(&mut bytes), format)
        .expect("encode test image");
    bytes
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
        make_solid_image_bytes(4, 4, [10, 20, 30, 255], RasterImageFormat::Png),
    )
    .unwrap();

    fs::write(
        &bmp_file,
        make_solid_image_bytes(4, 4, [40, 50, 60, 255], RasterImageFormat::Bmp),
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
    let clipboard_bmp = make_solid_image_bytes(6, 6, [200, 100, 50, 255], RasterImageFormat::Bmp);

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
    let preview_bmp = make_solid_image_bytes(3, 3, [90, 80, 70, 255], RasterImageFormat::Bmp);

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
            make_solid_image_bytes(4, 4, [i * 50, 15, 25, 255], RasterImageFormat::Png),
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
        make_solid_image_bytes(4, 4, [11, 22, 33, 255], RasterImageFormat::Png),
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
async fn clicking_composer_send_and_stop_buttons_preserve_focus_and_sibling_caches(
    cx: &mut TestAppContext,
) {
    let mut h = AppTestHarness::new(cx);

    let (_, chat) = h.create_workspace_and_chat(
        Path::new("/tmp/click-repo"),
        Some("Click"),
        None,
        Some("Click Chat"),
    );

    let composer = h.composer();
    let input_focus = composer.read_with(h.visual_cx, |c, cx| c.input_focus_handle(cx));

    composer.update_in(h.visual_cx, |composer, window, cx| {
        window.focus(&input_focus, cx);
        composer.set_draft_text("Hello click", window, cx);
    });
    h.park();

    let send_bounds = h
        .bounds("composer-send-btn")
        .expect("composer-send-btn rendered");
    h.move_mouse(send_bounds.center());

    let is_input_focused =
        |vcx: &mut VisualTestContext| vcx.update(|window, _| input_focus.is_focused(window));

    let view = h.view.clone();

    let read_counts = |vcx: &mut VisualTestContext| {
        view.read_with(vcx, |v, cx| {
            let ws_view = v.workspace_view().read(cx);
            let chat_view = ws_view
                .active_chat_pane()
                .expect("active chat pane mounted");

            (
                v.topbar_render_count(cx),
                v.sidebar_render_count(cx),
                chat_view.read(cx).render_count(),
                ws_view.composer_view().read(cx).render_count(),
                ws_view.status_bar().read(cx).render_count(),
            )
        })
    };

    assert!(is_input_focused(h.visual_cx));
    let (topbar_0, sidebar_0, chat_0, composer_0, status_0) = read_counts(h.visual_cx);
    h.visual_cx
        .simulate_mouse_down(send_bounds.center(), MouseButton::Left, Modifiers::none());
    h.park();

    assert!(
        is_input_focused(h.visual_cx),
        "MouseDown on Send must not steal focus from the composer input"
    );
    assert_eq!(
        h.draft_text(),
        "Hello click",
        "Send must trigger on MouseUp, not MouseDown"
    );

    let (topbar_1, sidebar_1, chat_1, composer_1, status_1) = read_counts(h.visual_cx);

    assert_eq!(
        topbar_1, topbar_0,
        "MouseDown on Send must keep TopbarView cached"
    );
    assert_eq!(
        sidebar_1, sidebar_0,
        "MouseDown on Send must keep SidebarView cached"
    );
    assert_eq!(
        chat_1, chat_0,
        "MouseDown on Send must keep ChatView cached"
    );
    assert_eq!(
        status_1, status_0,
        "MouseDown on Send must keep StatusBar cached"
    );
    assert!(
        composer_1 > composer_0,
        "MouseDown on Send should redraw ComposerView for active feedback"
    );

    h.visual_cx
        .simulate_mouse_up(send_bounds.center(), MouseButton::Left, Modifiers::none());
    h.park();

    assert!(
        is_input_focused(h.visual_cx),
        "MouseUp on Send must keep focus on the composer input"
    );

    let (topbar_2, _sidebar_2, _chat_2, composer_2, status_2) = read_counts(h.visual_cx);

    assert_eq!(
        topbar_2, topbar_0,
        "MouseUp on Send must keep TopbarView cached"
    );
    assert_eq!(
        status_2, status_0,
        "MouseUp on Send must keep StatusBar cached"
    );
    assert!(
        composer_2 > composer_1,
        "MouseUp on Send should redraw ComposerView to clear active state"
    );

    // Allow the Send click's background pre-trust check to settle before isolating Stop clicks.
    h.runtime.flush_db().await;
    h.park();

    composer.update_in(h.visual_cx, |composer, window, cx| {
        composer.clear_draft(window, cx);
    });
    let chat_view = h.active_chat_view();

    chat_view.update(h.visual_cx, |pane, cx| {
        pane.apply_patches_batch(
            &[ChatPatch {
                chat_id: chat.chat_id.clone(),
                from_revision: 0,
                to_revision: 1,
                ops: vec![ViewOp::ReplaceSlot {
                    slot: ViewSlotPatch::Phase(ChatPhase::Prompting),
                }],
            }],
            cx,
        );
    });

    h.park();

    let stop_bounds = h
        .bounds("composer-stop-btn")
        .expect("composer-stop-btn rendered");
    h.move_mouse(stop_bounds.center());
    let (topbar_s0, sidebar_s0, chat_s0, composer_s0, status_s0) = read_counts(h.visual_cx);

    h.visual_cx
        .simulate_mouse_down(stop_bounds.center(), MouseButton::Left, Modifiers::none());
    h.park();
    assert!(
        is_input_focused(h.visual_cx),
        "MouseDown on Stop must not steal focus from the composer input"
    );

    let (topbar_s1, sidebar_s1, chat_s1, composer_s1, status_s1) = read_counts(h.visual_cx);

    assert_eq!(
        topbar_s1, topbar_s0,
        "MouseDown on Stop must keep TopbarView cached"
    );
    assert_eq!(
        sidebar_s1, sidebar_s0,
        "MouseDown on Stop must keep SidebarView cached"
    );
    assert_eq!(
        chat_s1, chat_s0,
        "MouseDown on Stop must keep ChatView cached"
    );
    assert_eq!(
        status_s1, status_s0,
        "MouseDown on Stop must keep StatusBar cached"
    );
    assert!(
        composer_s1 > composer_s0,
        "MouseDown on Stop should redraw ComposerView for active feedback"
    );

    h.visual_cx
        .simulate_mouse_up(stop_bounds.center(), MouseButton::Left, Modifiers::none());
    h.park();
    assert!(
        is_input_focused(h.visual_cx),
        "MouseUp on Stop must keep focus on the composer input"
    );

    let (topbar_s2, sidebar_s2, _chat_s2, composer_s2, status_s2) = read_counts(h.visual_cx);

    assert_eq!(
        topbar_s2, topbar_s0,
        "MouseUp on Stop must keep TopbarView cached"
    );
    assert_eq!(
        sidebar_s2, sidebar_s0,
        "MouseUp on Stop must keep SidebarView cached"
    );
    assert_eq!(
        status_s2, status_s0,
        "MouseUp on Stop must keep StatusBar cached"
    );
    assert!(
        composer_s2 > composer_s1,
        "MouseUp on Stop should redraw ComposerView to clear active state"
    );
}

#[gpui::test]
async fn live_composer_mouse_click_model_switch_updates_backend_and_turn_after_provider_switch(
    cx: &mut TestAppContext,
) {
    struct LiveModelTrackingClient {
        current_model: Arc<Mutex<String>>,
        current_effort: Arc<Mutex<String>>,
        prompt_models: Arc<Mutex<Vec<String>>>,
        config_calls: Arc<Mutex<Vec<(String, String)>>>,
        models: Vec<ConfigSelectOption>,
    }

    impl LiveModelTrackingClient {
        fn build_options(&self) -> Vec<ChatConfigOption> {
            vec![
                select_config_option("mode", "Mode", "auto", &[("auto", "Auto")]),
                ChatConfigOption::select(
                    "model",
                    "Model",
                    self.current_model.lock().clone(),
                    self.models.clone(),
                ),
                select_config_option(
                    "thought_level",
                    "Effort",
                    self.current_effort.lock().clone(),
                    &[("low", "Low"), ("high", "High")],
                ),
            ]
        }
    }

    impl TestAgentClient for LiveModelTrackingClient {
        fn start_chat(
            &self,
            _cwd: String,
            _additional_dirs: Vec<String>,
            _mcp_servers: Vec<McpServerConfig>,
        ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
            let options = self.build_options();

            Box::pin(async move {
                Ok(ChatSessionStart {
                    external_chat_id: ExternalChatId::from("codex-thread-1"),
                    config_options: options,
                    commands: Vec::new(),
                })
            })
        }

        fn load_chat(
            &self,
            _id: ExternalChatId,
            cwd: String,
            additional_dirs: Vec<String>,
            mcp_servers: Vec<McpServerConfig>,
        ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
            self.start_chat(cwd, additional_dirs, mcp_servers)
        }

        fn fork_chat(
            &self,
            _source_external_chat_id: ExternalChatId,
            cwd: String,
            additional_dirs: Vec<String>,
            mcp_servers: Vec<McpServerConfig>,
        ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>> {
            self.start_chat(cwd, additional_dirs, mcp_servers)
        }

        fn send_prompt(
            &self,
            _id: ExternalChatId,
            _submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
            let active_model = self.current_model.lock().clone();
            self.prompt_models.lock().push(active_model);

            Box::pin(async {
                Ok(PromptOutcome {
                    stop_reason: PromptStopReason::EndTurn,
                    usage: None,
                })
            })
        }

        fn set_config_option(
            &self,
            _id: ExternalChatId,
            config_id: String,
            value: String,
        ) -> BoxFuture<'_, Result<Vec<ChatConfigOption>, ChatError>> {
            self.config_calls
                .lock()
                .push((config_id.clone(), value.clone()));

            if config_id == "model" {
                *self.current_model.lock() = value;
            } else if config_id == "thought_level" {
                *self.current_effort.lock() = value;
            }

            let options = self.build_options();
            Box::pin(async move { Ok(options) })
        }
    }

    let project_dir = TempDir::new().expect("project dir");

    let seven_models: Vec<ConfigSelectOption> = (1..=7)
        .map(|i| {
            ConfigSelectOption::new(format!("model-{i}"), format!("Model {i}"))
                .with_description(format!("Description {i}"))
        })
        .collect();

    let current_model = Arc::new(Mutex::new("model-1".to_string()));
    let current_effort = Arc::new(Mutex::new("high".to_string()));
    let prompt_models = Arc::new(Mutex::new(Vec::new()));
    let config_calls = Arc::new(Mutex::new(Vec::new()));
    let spawn_envs = Arc::new(Mutex::new(Vec::new()));

    let cm = Arc::clone(&current_model);
    let ce = Arc::clone(&current_effort);
    let pm = Arc::clone(&prompt_models);
    let cc = Arc::clone(&config_calls);
    let se = Arc::clone(&spawn_envs);

    let factory = fn_client_factory(move |request| {
        se.lock().push(request.env_overrides.clone());
        let (_tx, rx) = mpsc::unbounded_channel();

        let client: SharedAgentClient = Arc::new(LiveModelTrackingClient {
            current_model: Arc::clone(&cm),
            current_effort: Arc::clone(&ce),
            prompt_models: Arc::clone(&pm),
            config_calls: Arc::clone(&cc),
            models: seven_models.clone(),
        });

        Ok((client, rx))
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
        config_calls
            .lock()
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
async fn composer_context_usage_popover_isolates_redraws_and_renders_details(
    cx: &mut TestAppContext,
) {
    let mut h = AppTestHarness::builder().raw().mount_ready(cx).await;
    let root = h.temp_dir.path().to_path_buf();
    let (ws, chat_a) =
        h.create_workspace_and_chat(&root, Some("ContextUsageTest"), None, Some("Chat A"));
    let composer = h.composer();
    let popover = composer.read_with(h.visual_cx, |c, _| c.context_usage_popover_for_test());
    let provider_id = ProviderId::from("claude");

    let segment = |label: &str, tokens: u64| ContextSegment {
        label: label.to_string(),
        tokens,
        color: None,
        deferred: false,
    };

    let sync_slots = |vcx: &mut VisualTestContext, slots: &ViewSlots, chat_id: ChatId| {
        composer.update(vcx, |composer, cx| {
            composer.sync_session(
                ComposerSessionState::from_slots(
                    Some(ws.clone()),
                    provider_id.clone(),
                    ProviderType::Claude,
                    true,
                    slots,
                    false,
                )
                .with_chat_id(chat_id),
                cx,
            );
        });

        vcx.run_until_parked();
    };

    let initial_slots = ViewSlots {
        phase: ChatPhase::Ready,
        usage: Some(ContextUsage {
            used_tokens: 150_000,
            window_tokens: 200_000,
            current: Some(TokenUsageBreakdown {
                total_tokens: 150_000,
                input_tokens: Some(140_000),
                cache_read_input_tokens: Some(110_000),
                cache_write_input_tokens: Some(10_000),
                output_tokens: Some(10_000),
                reasoning_output_tokens: None,
            }),
            cumulative: Some(ScopedTokenUsage {
                scope: ContextUsageScope::LastTurn,
                breakdown: TokenUsageBreakdown {
                    total_tokens: 310_000,
                    input_tokens: Some(295_000),
                    cache_read_input_tokens: Some(250_000),
                    cache_write_input_tokens: Some(20_000),
                    output_tokens: Some(15_000),
                    reasoning_output_tokens: None,
                },
            }),
        }),
        ..ViewSlots::default()
    };
    sync_slots(h.visual_cx, &initial_slots, chat_a.chat_id.clone());

    let trigger_bounds = h
        .bounds("composer-context-usage")
        .expect("18px ring trigger must render when usage is present");

    // Updating only composition & session stats while the popover is closed and ring ratio
    // is unchanged must NOT redraw ComposerView or ContextUsagePopover.
    let composer_renders_before = composer.read_with(h.visual_cx, |c, _| c.render_count());
    let popover_renders_before = popover.read_with(h.visual_cx, |p, _| p.render_count());

    let enriched_slots = ViewSlots {
        context_composition: Some(ContextComposition {
            segments: vec![
                segment("System prompt", 25_000),
                segment("Messages", 125_000),
            ],
            used_tokens: 150_000,
            max_tokens: Some(200_000),
            raw_max_tokens: None,
            auto_compact_threshold: None,
        }),
        session_stats: Some(ChatSessionStats {
            turns: 3,
            steps: 9,
            model_ms: 42_000,
            tool_ms: 8_000,
            decode_tokens: 3_000,
            decode_ms: 30_000,
        }),
        ..initial_slots.clone()
    };
    sync_slots(h.visual_cx, &enriched_slots, chat_a.chat_id.clone());

    assert_eq!(
        composer.read_with(h.visual_cx, |c, _| c.render_count()),
        composer_renders_before,
        "detail-only context updates must not redraw ComposerView"
    );
    assert_eq!(
        popover.read_with(h.visual_cx, |p, _| p.render_count()),
        popover_renders_before,
        "closed popover with unchanged ring ratio must skip redraw"
    );

    // Updating usage ratio while visible must redraw only the leaf popover, never ComposerView.
    let higher_usage_slots = ViewSlots {
        usage: Some(ContextUsage {
            used_tokens: 170_000,
            ..enriched_slots.usage.unwrap()
        }),
        ..enriched_slots.clone()
    };
    sync_slots(h.visual_cx, &higher_usage_slots, chat_a.chat_id.clone());
    assert!(
        popover.read_with(h.visual_cx, |p, _| p.render_count()) > popover_renders_before,
        "leaf ring entity must redraw when ratio changes"
    );

    // Opening the popover mounts the detail card with adaptive height showing every section.
    popover.update(h.visual_cx, |p, cx| {
        p.open_popover_for_test(trigger_bounds, cx);
    });
    h.park();

    let popover_bounds = h
        .bounds("composer-context-usage-popover")
        .expect("context usage detail popover card must mount when opened");
    let cumulative_bounds = h
        .bounds("composer-context-usage-section-cumulative")
        .expect("cumulative usage section must render inside the popover");

    assert!(
        f32::from(popover_bounds.size.height) > 480.0,
        "full 4-section popover must grow past the old 384px body cap, got {}",
        f32::from(popover_bounds.size.height)
    );
    assert!(
        f32::from(cumulative_bounds.bottom()) <= f32::from(popover_bounds.bottom()) + 0.5,
        "last section must fit completely inside popover bounds without clipping: section bottom {} > card bottom {}",
        f32::from(cumulative_bounds.bottom()),
        f32::from(popover_bounds.bottom())
    );

    // Adding more composition segments must further expand the popover height automatically.
    let expanded_composition_slots = ViewSlots {
        context_composition: Some(ContextComposition {
            segments: vec![
                segment("System prompt", 25_000),
                segment("System tools", 18_000),
                segment("MCP tools", 12_000),
                segment("Memory files", 8_000),
                segment("Custom agents", 6_000),
                segment("Messages", 101_000),
            ],
            used_tokens: 170_000,
            max_tokens: Some(200_000),
            raw_max_tokens: None,
            auto_compact_threshold: None,
        }),
        ..higher_usage_slots.clone()
    };

    sync_slots(
        h.visual_cx,
        &expanded_composition_slots,
        chat_a.chat_id.clone(),
    );

    let expanded_popover_bounds = h
        .bounds("composer-context-usage-popover")
        .expect("expanded popover bounds");
    let expanded_cumulative_bounds = h
        .bounds("composer-context-usage-section-cumulative")
        .expect("expanded cumulative section bounds");

    assert!(
        f32::from(expanded_popover_bounds.size.height)
            > f32::from(popover_bounds.size.height) + 40.0,
        "adding 4 composition rows must increase popover height: before={}, after={}",
        f32::from(popover_bounds.size.height),
        f32::from(expanded_popover_bounds.size.height)
    );
    assert!(
        f32::from(expanded_cumulative_bounds.bottom())
            <= f32::from(expanded_popover_bounds.bottom()) + 0.5,
        "expanded popover must still show the last section completely without clipping: section bottom {} > card bottom {}",
        f32::from(expanded_cumulative_bounds.bottom()),
        f32::from(expanded_popover_bounds.bottom())
    );

    // Settled open popover must not keep redrawing while idle.
    let settled_renders = popover.read_with(h.visual_cx, |p, _| p.render_count());
    h.park();

    assert_eq!(
        popover.read_with(h.visual_cx, |p, _| p.render_count()),
        settled_renders,
        "settled open popover must incur zero idle redraws"
    );

    // Shrinking back to header-only usage must collapse popover height tightly around the header.
    let minimal_usage_slots = ViewSlots {
        phase: ChatPhase::Ready,
        usage: Some(ContextUsage::new(40_000, 200_000)),
        ..ViewSlots::default()
    };
    sync_slots(h.visual_cx, &minimal_usage_slots, chat_a.chat_id.clone());

    let minimal_popover_bounds = h
        .bounds("composer-context-usage-popover")
        .expect("minimal popover bounds");

    assert!(
        f32::from(minimal_popover_bounds.size.height) < 120.0,
        "header-only popover must shrink tightly to its content height, got {}",
        f32::from(minimal_popover_bounds.size.height)
    );

    // Switching chats immediately closes the popover.
    sync_slots(h.visual_cx, &ViewSlots::default(), ChatId::from("chat-b"));
    assert!(
        !popover.read_with(h.visual_cx, |p, _| p.is_popover_open()),
        "switching chats must close the context usage popover"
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
async fn switching_to_chat_tab_always_focuses_composer_across_entries(cx: &mut TestAppContext) {
    let mut h = AppTestHarness::builder().mount_ready(cx).await;
    let store = h.store();
    let overlays = h.overlays();

    let (ws, chat_a) = h.create_workspace_and_chat(
        Path::new("/tmp/nmd-tab-focus"),
        Some("TabFocus"),
        None,
        Some("Chat A"),
    );
    let chat_b = h.create_chat(&ws.id, None, Some("Chat B"));

    let composer_handle = h.view.read_with(h.visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_focus_handle(cx)
    });
    let root_handle = h.view.read_with(h.visual_cx, |v, cx| v.focus_handle(cx));

    // Open FindBar on Chat B so we verify switching back to a tab with FindBar open still focuses
    // composer instead of stranding focus.
    let mod_prefix = h.mod_prefix();
    h.keystrokes(&format!("{mod_prefix}-f"));
    assert!(!h.visual_cx.update(|w, _| composer_handle.is_focused(w)));

    // 1. Clicking Chat A row in Sidebar switches tabs and focuses composer.
    h.click(&format!("chat-row:{}", chat_a.chat_id.as_str()));
    assert!(
        h.visual_cx.update(|w, _| composer_handle.is_focused(w)),
        "clicking a chat tab in sidebar must focus composer"
    );

    // 2. Clicking Chat B (which still has FindBar open) in Sidebar focuses composer.
    let chat_b_sel = format!("chat-row:{}", chat_b.chat_id.as_str());
    h.click(&chat_b_sel);
    assert!(
        h.visual_cx.update(|w, _| composer_handle.is_focused(w)),
        "switching to a chat tab with FindBar open must focus composer"
    );

    // 3. Clicking the already-active chat tab in Sidebar restores composer focus when focus was
    //    away, and preserves sibling caches when composer is already focused.
    h.visual_cx.update(|w, cx| w.focus(&root_handle, cx));
    h.park();
    assert!(!h.visual_cx.update(|w, _| composer_handle.is_focused(w)));
    h.click(&chat_b_sel);
    assert!(
        h.visual_cx.update(|w, _| composer_handle.is_focused(w)),
        "re-clicking the active chat tab in sidebar must focus composer"
    );

    let view = h.view.clone();

    let read_counts = |vcx: &mut VisualTestContext| {
        view.read_with(vcx, |v, cx| {
            (
                v.topbar_render_count(cx),
                v.workspace_view()
                    .read(cx)
                    .status_bar()
                    .read(cx)
                    .render_count(),
            )
        })
    };
    let (topbar_before, status_before) = read_counts(h.visual_cx);

    h.click(&chat_b_sel);
    let (topbar_after, status_after) = read_counts(h.visual_cx);
    assert_eq!(
        topbar_after, topbar_before,
        "re-clicking active chat tab when composer is already focused must keep TopbarView cached"
    );
    assert_eq!(
        status_after, status_before,
        "re-clicking active chat tab when composer is already focused must keep StatusBar cached"
    );

    // 4. Switching to Feed and returning to the same Chat B tab must focus composer.
    store.update(h.visual_cx, |store, cx| {
        store.set_surface(ActiveSurface::Feed, cx);
    });
    h.park();
    h.visual_cx.update(|w, cx| w.focus(&root_handle, cx));
    h.park();
    assert!(!h.visual_cx.update(|w, _| composer_handle.is_focused(w)));

    h.select_chat(&chat_b.chat_id);
    assert!(
        h.visual_cx.update(|w, _| composer_handle.is_focused(w)),
        "returning from Feed to the active chat tab must focus composer"
    );

    // 5. Switching from a terminal tab back to a chat tab must focus composer.
    let term = store.update(h.visual_cx, |store, cx| {
        store
            .create_terminal_tab(Some(ws.id.clone()), None, None, cx)
            .expect("create workspace terminal")
    });

    h.park();
    h.visual_cx.update(|w, cx| w.focus(&root_handle, cx));
    h.park();
    assert!(!h.visual_cx.update(|w, _| composer_handle.is_focused(w)));

    h.select_chat(&chat_a.chat_id);
    let _ = term;
    assert!(
        h.visual_cx.update(|w, _| composer_handle.is_focused(w)),
        "switching from a terminal tab to a chat tab must focus composer"
    );

    // 6. Selecting a chat tab while dismissing a modal (e.g. QuickSearch) must focus composer
    //    instead of stranding focus on MainView.
    overlays.update(h.visual_cx, |o, cx| o.open_quick_search(cx));
    h.park();
    assert!(!h.visual_cx.update(|w, _| composer_handle.is_focused(w)));
    store.update(h.visual_cx, |store, cx| {
        store.select_chat(&chat_b.chat_id, cx);
    });
    overlays.update(h.visual_cx, |o, cx| o.dismiss_dialogs(cx));
    h.park();
    assert!(
        h.visual_cx.update(|w, _| composer_handle.is_focused(w)),
        "closing QuickSearch after selecting a chat tab must focus composer"
    );

    // 7. Cmd/Ctrl+2 targets the already-active Chat B tab (index 1 after newest Terminal tab)
    //    and restores composer focus when focus was away; Ctrl+Tab switches to Chat A and focuses
    //    composer too.
    h.visual_cx.update(|w, cx| w.focus(&root_handle, cx));
    h.park();
    assert!(!h.visual_cx.update(|w, _| composer_handle.is_focused(w)));

    h.keystrokes(&format!("{mod_prefix}-2"));
    assert_eq!(h.active_chat_id(), Some(chat_b.chat_id.clone()));
    assert!(
        h.visual_cx.update(|w, _| composer_handle.is_focused(w)),
        "SelectTab shortcut targeting an active chat tab must focus composer"
    );

    h.visual_cx.update(|w, cx| w.focus(&root_handle, cx));
    h.park();
    assert!(!h.visual_cx.update(|w, _| composer_handle.is_focused(w)));

    h.keystrokes("ctrl-tab");
    assert_eq!(h.active_chat_id(), Some(chat_a.chat_id.clone()));
    assert!(
        h.visual_cx.update(|w, _| composer_handle.is_focused(w)),
        "Ctrl+Tab switching to another chat tab must focus composer"
    );
}

#[gpui::test]
async fn composer_persists_and_restores_multi_tab_drafts_with_media_and_refs_across_restart(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let ws_dir = TempDir::new().expect("workspace dir");

    let bridge = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("open disk bridge");
    init_test_app(cx);
    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);
    wait_for_runtime(&bridge, visual_cx).await;
    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let (chat_a, chat_b) = store.update(visual_cx, |store, cx| {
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

    visual_cx.run_until_parked();
    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    let rev_before = store.read_with(visual_cx, |s, _| {
        (
            s.data_revision(),
            s.settings_revision(),
            s.chats_catalog_revision(),
            s.feed_revision(),
        )
    });

    let file_ref = FileReference {
        relative_path: "src/auth.rs".to_string(),
        absolute_path: ws_dir
            .path()
            .join("src/auth.rs")
            .to_string_lossy()
            .to_string(),
        reference_type: FileReferenceType::File,
    };

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Refactor auth pipeline", window, cx);
        composer.attach_image_for_test(TINY_PNG.to_vec(), "image/png", cx);
        composer.add_file_reference(file_ref.clone(), Some(window), cx);
    });

    visual_cx.run_until_parked();

    // Persisting drafts must never bump AppState UI revisions (zero extra redraws while typing).
    let rev_after = store.read_with(visual_cx, |s, _| {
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
    store.update(visual_cx, |store, cx| {
        store.select_chat(&chat_b.chat_id, cx);
    });
    visual_cx.run_until_parked();
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Follow up on benchmarks", window, cx);
    });

    // Immediately flush (simulating window close / quit / update restart before debounce fires).
    view.update(visual_cx, |main_view, cx| {
        main_view.flush_pending_drafts(cx);
    });
    bridge.shutdown().await;

    // Reopen SQLite + BlobStore from disk to verify cross-restart recovery and blob GC protection.
    let reopened = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("reopen disk bridge");
    let prune_before = reopened
        .prune_orphan_blobs()
        .await
        .expect("prune blobs with active draft");
    assert_eq!(
        prune_before.pruned_count, 0,
        "draft image blob must be protected by transcript_media_refs across restarts"
    );

    let (reopened_view, reopened_cx) = mount_main_view(reopened.clone(), cx);
    wait_for_runtime(&reopened, reopened_cx).await;
    let reopened_store = reopened_view.read_with(reopened_cx, |v, _| v.state().clone());
    let reopened_composer = reopened_view.read_with(reopened_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    // Active Tab B's draft is restored immediately on startup.
    assert_eq!(
        reopened_store.read_with(reopened_cx, |s, _| s.active_chat_id().cloned()),
        Some(chat_b.chat_id.clone())
    );
    assert_eq!(
        reopened_composer.read_with(reopened_cx, |c, cx| c.draft_text(cx)),
        "Follow up on benchmarks"
    );

    // Switching to Tab A restores its text, image attachment, and @ file reference.
    reopened_store.update(reopened_cx, |store, cx| {
        store.select_chat(&chat_a.chat_id, cx);
    });
    reopened_cx.run_until_parked();

    assert_eq!(
        reopened_composer.read_with(reopened_cx, |c, cx| c.draft_text(cx)),
        "Refactor auth pipeline"
    );
    assert_eq!(
        reopened_composer.read_with(reopened_cx, |c, _| c.attachments_len()),
        1
    );
    assert_eq!(
        reopened_composer.read_with(reopened_cx, |c, _| c.references().to_vec()),
        vec![file_ref]
    );

    // Manually clearing Tab B removes its persisted draft immediately.
    reopened_store.update(reopened_cx, |store, cx| {
        store.select_chat(&chat_b.chat_id, cx);
    });
    reopened_cx.run_until_parked();
    reopened_composer.update_in(reopened_cx, |composer, window, cx| {
        composer.set_draft_text("", window, cx);
    });
    reopened_cx.run_until_parked();
    reopened.flush_db().await;
    let chat_b_id = chat_b.chat_id.clone();

    assert!(
        reopened
            .db_for_test()
            .read(move |db| db.get_draft(&chat_b_id))
            .await
            .expect("query cleared draft")
            .is_none(),
        "manually clearing composer input must delete the persisted draft"
    );

    // Deleting Tab A removes its draft row and releases its blob reference for pruning.
    reopened_store.update(reopened_cx, |store, cx| {
        store
            .delete_chat(&chat_a.chat_id, cx)
            .expect("delete chat A");
    });

    reopened_cx.run_until_parked();
    reopened.flush_db().await;
    let chat_a_id = chat_a.chat_id.clone();

    assert!(
        reopened
            .db_for_test()
            .read(move |db| db.get_draft(&chat_a_id))
            .await
            .expect("query deleted chat draft")
            .is_none(),
        "deleting a chat must delete its persisted draft"
    );

    let prune_after = reopened
        .prune_orphan_blobs()
        .await
        .expect("prune blobs after chat deletion");
    assert_eq!(
        prune_after.pruned_count, 1,
        "deleting a chat with an unsent image draft must release the image blob for GC"
    );
}

#[gpui::test]
async fn composer_clears_persisted_draft_on_submit_and_preserves_stashed_draft_during_queued_edit(
    cx: &mut TestAppContext,
) {
    let ws_dir = TempDir::new().expect("workspace dir");
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let release_signal = Arc::new(Mutex::new(Some(release_rx)));
    let signal_for_factory = Arc::clone(&release_signal);

    let (factory, _handle) = ScriptedAgentClient::builder()
        .default_turn(move |_sub| {
            let signal = Arc::clone(&signal_for_factory);

            TurnScript::custom(move |submission, tx| {
                let signal = Arc::clone(&signal);

                async move {
                    if submission.text == "hold_turn" {
                        let _ = tx.send(ClientEvent::main_transcript(
                            TranscriptEvent::AssistantTextDelta("holding...".to_string()),
                        ));
                        let rx = signal.lock().take();

                        if let Some(rx) = rx {
                            let _ = rx.await;
                        }
                    } else {
                        let _ = tx.send(ClientEvent::main_transcript(
                            TranscriptEvent::AssistantTextDelta(format!(
                                "done:{}",
                                submission.text
                            )),
                        ));
                    }

                    Ok(PromptOutcome {
                        stop_reason: PromptStopReason::EndTurn,
                        usage: None,
                    })
                }
            })
        })
        .build_factory();

    let mut h = AppTestHarness::builder()
        .with_factory(factory)
        .mount_ready(cx)
        .await;
    let store = h.store();
    let (_, chat) =
        h.create_workspace_and_chat(ws_dir.path(), Some("QueueDraft"), None, Some("QueueChat"));
    let composer = h.composer();

    // Start a blocking turn and queue a follow-up item.
    h.submit_prompt("hold_turn");

    assert!(
        pump_until(h.visual_cx, |vcx| {
            store.read_with(vcx, |s, _| {
                s.chats()
                    .iter()
                    .find(|c| c.chat_id == chat.chat_id)
                    .is_some_and(|c| c.phase == ChatPhase::Prompting)
            })
        })
        .await,
        "initial turn must enter prompting"
    );

    h.submit_prompt("queued item");
    h.wait_visible("queued-edit:0").await;

    // Type a real unsent draft, then enter queued-prompt edit mode and modify the queued text.
    h.set_draft("real unsent draft");
    h.click_no_park("queued-edit:0");
    h.wait_visible("queued-editing-banner").await;

    composer.update_in(h.visual_cx, |composer, window, cx| {
        composer.set_draft_text("editing queued text", window, cx);
    });

    // Flushing while editing a queued prompt must preserve the stashed real draft, not the queued text.
    h.view.update(h.visual_cx, |main_view, cx| {
        main_view.flush_pending_drafts(cx);
    });
    h.runtime.flush_db().await;

    let chat_id_check = chat.chat_id.clone();

    let saved = h
        .runtime
        .db_for_test()
        .read(move |db| db.get_draft(&chat_id_check))
        .await
        .expect("read draft during queued edit")
        .expect("stashed draft must be persisted");
    assert_eq!(saved.text, "real unsent draft");

    // Cancel queued edit, finish turn, submit the real draft, and confirm SQLite draft is cleared.
    h.click("queued-editing-cancel");
    let _ = release_tx.send(());

    assert!(
        pump_until(h.visual_cx, |vcx| {
            store.read_with(vcx, |s, _| {
                s.chats()
                    .iter()
                    .find(|c| c.chat_id == chat.chat_id)
                    .is_some_and(|c| c.phase == ChatPhase::Ready)
            })
        })
        .await,
        "held turn and queued follow-up must complete"
    );

    composer.update_in(h.visual_cx, |composer, window, cx| {
        composer.submit_current(window, cx);
    });
    h.park();
    h.runtime.flush_db().await;

    let chat_id_after = chat.chat_id.clone();

    assert!(
        h.runtime
            .db_for_test()
            .read(move |db| db.get_draft(&chat_id_after))
            .await
            .expect("read draft after submit")
            .is_none(),
        "submitting a prompt must delete its persisted draft"
    );
}

#[gpui::test]
async fn composer_debounced_save_and_missing_blob_pruning(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let ws_dir = TempDir::new().expect("workspace dir");

    let bridge = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("open disk bridge");
    init_test_app(cx);
    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);
    wait_for_runtime(&bridge, visual_cx).await;
    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let chat = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                ws_dir.path().to_string_lossy().to_string(),
                Some("DebounceDraft".to_string()),
                cx,
            )
            .expect("add workspace");

        store
            .create_chat(Some(ws.id), None, Some("AutoSave".to_string()), cx)
            .expect("create chat")
    });

    visual_cx.run_until_parked();
    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    // 1. Typing text persists automatically once the debounce timer fires (no manual flush).
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Debounced draft text", window, cx);
    });
    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(350));
    visual_cx.run_until_parked();
    bridge.flush_db().await;
    let chat_id_check = chat.chat_id.clone();

    let saved = bridge
        .db_for_test()
        .read(move |db| db.get_draft(&chat_id_check))
        .await
        .expect("read debounced draft")
        .expect("debounced draft must be written to SQLite");
    assert_eq!(saved.text, "Debounced draft text");

    // 2. Attach an image, delete the underlying blob file on disk before reopening, and verify
    //    rehydration gracefully prunes the missing attachment while keeping the draft text.
    composer.update_in(visual_cx, |composer, _window, cx| {
        composer.attach_image_for_test(TINY_PNG.to_vec(), "image/png", cx);
    });
    visual_cx.run_until_parked();
    bridge.shutdown().await;
    let blobs_dir = temp_dir.path().join("blobs");

    if blobs_dir.exists() {
        fs::remove_dir_all(&blobs_dir).expect("remove blobs dir to simulate missing media");
    }

    let reopened = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("reopen disk bridge");

    let (reopened_view, reopened_cx) = mount_main_view(reopened.clone(), cx);
    wait_for_runtime(&reopened, reopened_cx).await;
    let reopened_composer = reopened_view.read_with(reopened_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    assert!(
        pump_until(reopened_cx, |vcx| {
            reopened_composer.read_with(vcx, |c, _| c.attachments_len() == 0)
        })
        .await,
        "missing draft image blobs must be pruned from composer after restart"
    );

    assert_eq!(
        reopened_composer.read_with(reopened_cx, |c, cx| c.draft_text(cx)),
        "Debounced draft text"
    );
    reopened.flush_db().await;
    let chat_id_after = chat.chat_id.clone();

    let cleaned = reopened
        .db_for_test()
        .read(move |db| db.get_draft(&chat_id_after))
        .await
        .expect("read cleaned draft")
        .expect("draft text must remain after pruning missing blob");
    assert_eq!(cleaned.text, "Debounced draft text");
    assert!(cleaned.attachments.is_empty());
}

#[gpui::test]
async fn composer_up_down_recalls_chat_history_preserves_draft_and_avoids_completion_hijack(
    cx: &mut TestAppContext,
) {
    let ws_id = WorkspaceId::from("ws-prompt-history");
    let chat_a_id = ChatId::from("chat-prompt-history-a");
    let chat_b_id = ChatId::from("chat-prompt-history-b");

    // Seed workspace, two persisted chats, and Chat A's transcript in SQLite before mounting.
    let mut h = AppTestHarness::builder()
        .seed_db({
            let ws_id = ws_id.clone();
            let chat_a_id = chat_a_id.clone();
            let chat_b_id = chat_b_id.clone();

            move |db, root| {
                let root_path = root.to_string_lossy().to_string();
                let ws =
                    test_workspace_config(ws_id.as_str(), "HistoryWS", root_path.clone(), 1_000);
                db.upsert_workspace(&ws, None)?;

                let make_record = |chat_id: &ChatId, title: &str, tab_order: i64| {
                    let mut rec = test_chat_record(
                        chat_id.as_str(),
                        &ws_id,
                        ProviderType::Claude,
                        root_path.clone(),
                        title,
                        1_000,
                    );
                    rec.tab_order = tab_order;
                    rec.updated_at_ms = 2_000;
                    rec.last_activity_at_ms = Some(2_000);

                    rec
                };
                db.upsert_chat(&make_record(&chat_a_id, "Chat A", 0))?;
                db.upsert_chat(&make_record(&chat_b_id, "Chat B", 1))?;

                db.append_transcript_items(
                    &chat_a_id,
                    0,
                    &[
                        user_msg_at("hist-u1", 1, "first prompt", 1_000),
                        assistant_msg_at("hist-a1", 1, "assistant reply", false, 1_001),
                        user_msg_at("hist-u2", 2, "multi line\nsecond line", 2_000),
                        user_msg_at("hist-u3", 3, "/review", 3_000),
                    ],
                )
            }
        })
        .mount_ready(cx)
        .await;

    let store = h.store();

    // Select Chat A so ComposerView hydrates its per-chat history from transcript_items.
    h.select_chat(&chat_a_id);
    let composer = h.composer();

    assert!(
        pump_until(h.visual_cx, |vcx| {
            composer.read_with(vcx, |c, _| c.prompt_history_len_for_test() == 3)
        })
        .await,
        "Chat A prompt history should hydrate from SQLite transcript_items"
    );

    // Type an unsent draft and persist it before browsing history.
    composer.update_in(h.visual_cx, |composer, window, cx| {
        composer.set_draft_text("unsent draft", window, cx);
        window.focus(&composer.input_focus_handle(cx), cx);
    });
    h.park();

    // 1. First Up recalls "/review" without popping open slash completion.
    h.keystrokes("up");
    assert_eq!(h.draft_text(), "/review");
    assert_eq!(
        composer.read_with(h.visual_cx, |c, _| c.completion_item_count()),
        0,
        "recalling a slash prompt from history must not open completion popup"
    );

    // 2. Second Up recalls multiline prompt (cursor placed at start -> next Up skips immediately).
    h.keystrokes("up");
    assert_eq!(h.draft_text(), "multi line\nsecond line");

    // 3. Third Up immediately steps to "first prompt" in a single tap.
    h.keystrokes("up");
    assert_eq!(h.draft_text(), "first prompt");

    // 4. Down steps forward back through history and finally restores the stashed draft.
    h.keystrokes("down");
    assert_eq!(h.draft_text(), "multi line\nsecond line");
    h.keystrokes("down");
    assert_eq!(h.draft_text(), "/review");
    h.keystrokes("down");
    assert_eq!(h.draft_text(), "unsent draft");

    // 5. Switching tabs while browsing history unmodified must preserve Chat A's real draft
    //    and keep Chat B's history isolated.
    h.keystrokes("up");
    assert_eq!(h.draft_text(), "/review");

    h.select_chat(&chat_b_id);
    assert_eq!(h.draft_text(), "", "Chat B starts empty");

    composer.update_in(h.visual_cx, |composer, window, cx| {
        window.focus(&composer.input_focus_handle(cx), cx);
    });
    h.park();
    h.keystrokes("up");

    assert_eq!(
        h.draft_text(),
        "",
        "Chat B has no history of its own and must not leak Chat A history"
    );

    // Optimistic in-memory recording works immediately in Chat B with zero DB writes.
    composer.update(h.visual_cx, |composer, cx| {
        composer.record_submitted_prompt(Some(&chat_b_id), "chat B fresh prompt", cx);
    });
    h.keystrokes("up");
    assert_eq!(h.draft_text(), "chat B fresh prompt");

    // Returning to Chat A restores the real unsent draft (not "/review").
    h.select_chat(&chat_a_id);
    assert_eq!(h.draft_text(), "unsent draft");
    assert_eq!(
        store.read_with(h.visual_cx, |s, _| {
            s.draft_for_chat(&chat_a_id).map(|d| d.text.clone())
        }),
        Some("unsent draft".to_string())
    );

    // 6. Editing a recalled history entry detaches from browsing mode so Down does not overwrite it.
    composer.update_in(h.visual_cx, |composer, window, cx| {
        window.focus(&composer.input_focus_handle(cx), cx);
    });
    h.park();
    h.keystrokes("up");
    assert_eq!(h.draft_text(), "/review");

    h.keystrokes("space");
    assert_eq!(h.draft_text(), "/review ");
    h.keystrokes("down");

    assert_eq!(
        h.draft_text(),
        "/review ",
        "editing a recalled entry must detach from history browsing"
    );
}
