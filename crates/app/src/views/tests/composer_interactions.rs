use std::fs;
use std::io::Cursor;
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    ClipboardEntry, ClipboardItem, ClipboardString, ExternalPaths, Focusable, Image, ImageFormat,
    Modifiers, MouseButton, OperatingSystem, TestAppContext, VisualTestContext, point, px,
};
use image::{ImageBuffer, ImageFormat as RasterImageFormat, Rgba};
use nmd_base::id::{ChatId, ExternalChatId, ProviderId, TranscriptItemId, WorkspaceId};
use nmd_chat::agent_client::{
    BoxFuture, ChatSessionStart, ClientEvent, PromptOutcome, PromptStopReason, PromptSubmission,
    SharedAgentClient,
};
use nmd_chat::error::ChatError;
use nmd_chat::test_support::{TestAgentClient, fn_client_factory, simple_client_factory};
use nmd_protocol::chat::{
    AssistantMessageItem, ChatConfigOption, ChatPatch, ChatPhase, ChatSnapshot, ConfigSelectOption,
    ContextUsage, FileReference, FileReferenceType, SlashCommand, TranscriptItem, UserMessageItem,
    ViewCursor, ViewOp, ViewSlotPatch, ViewSlots,
};
use nmd_protocol::provider::ProviderType;
use nmd_protocol::workspace::{ChatLifecycle, ChatType, WorkspaceType};
use nmd_storage::mcp::McpServerConfig;
use nmd_storage::preferences::AppPreferencesPatch;
use nmd_storage::provider::{PromptCacheTtl, ProviderApiConfig};
use nmd_storage::records::{ChatRecord, WorkspaceConfig};
use nmd_ui::EditPaste;
use parking_lot::Mutex;
use tempfile::TempDir;
use tokio::sync::{mpsc, oneshot};

use super::super::test_support::{
    click_debug, click_debug_no_park, init_test_app, mount_main_view, mount_main_view_raw,
    pump_until, wait_for_runtime, wait_until,
};
use super::helpers::{TINY_PNG, mock_capture_factory};
use crate::app_runtime::{AppRuntime, now_ms};
use crate::app_state::ActiveSurface;
use crate::views::composer_view::{ComposerEvent, ComposerSessionState, filter_model_options};

#[gpui::test]
async fn composer_at_mention_slash_completion_and_image_attachments_roundtrip(
    cx: &mut TestAppContext,
) {
    init_test_app(cx);
    let data_dir = TempDir::new().expect("data dir");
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

    let bridge = AppRuntime::open_in_memory_with_factory(
        data_dir.path(),
        Some(mock_capture_factory(Arc::clone(&captured))),
    )
    .expect("open runtime");
    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);
    wait_for_runtime(&bridge, visual_cx).await;
    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(
                project_dir.path().to_string_lossy().to_string(),
                Some("RichComposer".to_string()),
                cx,
            )
            .expect("add workspace")
    });

    let chat = store.update(visual_cx, |store, cx| {
        store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Composer Test".to_string()),
                cx,
            )
            .expect("create chat")
    });

    visual_cx.run_until_parked();

    let (chat_view, composer) = view.read_with(visual_cx, |v, cx| {
        let ws_view = v.workspace_view().read(cx);
        (
            ws_view.active_chat_view().expect("chat view"),
            ws_view.composer_view().clone(),
        )
    });

    // Inject slash commands into ChatView slots to exercise `/` completion immediately.
    chat_view.update(visual_cx, |pane, cx| {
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

    visual_cx.run_until_parked();

    // 1. Slash command completion (`/` merges built-in + agent commands; `/comp` -> `/compact `).
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("/", window, cx);
    });
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("composer-completion-popup")
            .is_some()
    );
    assert_eq!(
        composer.read_with(visual_cx, |c, _| c.completion_item_count()),
        9
    );
    assert!(
        visual_cx
            .debug_bounds("completion-builtin-badge:new")
            .is_some()
    );

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("/com", window, cx);
    });
    visual_cx.run_until_parked();
    assert_eq!(
        composer.read_with(visual_cx, |c, _| c.completion_item_count()),
        1
    );

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.confirm_completion_for_test(window, cx);
    });
    visual_cx.run_until_parked();

    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "/compact "
    );
    assert!(
        visual_cx
            .debug_bounds("composer-completion-popup")
            .is_none()
    );

    // 2. `@` file fuzzy search & chip insertion.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("inspect @alp", window, cx);
    });
    wait_until(visual_cx, 80, 15, |visual_cx| {
        composer.read_with(visual_cx, |c, _| c.completion_item_count()) > 0
    })
    .await;

    assert!(
        visual_cx
            .debug_bounds("composer-completion-popup")
            .is_some()
    );

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.confirm_completion_for_test(window, cx);
    });
    visual_cx.run_until_parked();

    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "inspect @src/alpha.rs "
    );
    assert!(
        visual_cx
            .debug_bounds("composer-completion-popup")
            .is_none(),
        "confirming @mention must keep inline path without reopening completion popup"
    );
    assert!(visual_cx.debug_bounds("composer-ref-chip:0").is_some());

    let refs = composer.read_with(visual_cx, |c, _| c.references().to_vec());
    assert_eq!(refs.len(), 1);
    assert_eq!(refs[0].relative_path, "src/alpha.rs");

    // 3. Image attachment via file drop/picker + thumbnail removal + direct BlobStore attachment.
    composer.update(visual_cx, |composer, cx| {
        composer.attach_paths_for_test(vec![project_dir.path().join("shot.png")], cx);
    });
    wait_until(visual_cx, 80, 15, |visual_cx| {
        composer.read_with(visual_cx, |c, _| c.attachments_len()) == 1
    })
    .await;
    assert_eq!(composer.read_with(visual_cx, |c, _| c.attachments_len()), 1);
    let thumb_bounds = visual_cx
        .debug_bounds("composer-att-thumb:0")
        .expect("composer attachment thumbnail");

    // Clicking the draft thumbnail must open the image lightbox preview.
    visual_cx.simulate_click(thumb_bounds.center(), Modifiers::none());
    let lightbox = view.read_with(visual_cx, |v, _| v.image_lightbox().clone());
    wait_until(visual_cx, 60, 10, |visual_cx| {
        lightbox.read_with(visual_cx, |lb, _| lb.is_ready())
    })
    .await;
    assert!(
        visual_cx.debug_bounds("image-lightbox-dialog").is_some(),
        "clicking composer attachment thumbnail must open lightbox"
    );
    assert_eq!(lightbox.read_with(visual_cx, |lb, _| lb.image_count()), 1);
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

    click_debug(visual_cx, "composer-remove-att:0");
    assert_eq!(composer.read_with(visual_cx, |c, _| c.attachments_len()), 0);
    assert!(
        !view
            .read_with(visual_cx, |v, _| v.overlays().clone())
            .read_with(visual_cx, |o, _| o.is_image_lightbox_open()),
        "clicking remove button must not reopen lightbox"
    );

    // Re-attach PNG bytes directly and submit the prompt.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.attach_image_for_test(TINY_PNG.to_vec(), "image/png", cx);
        composer.submit_current(window, cx);
    });
    wait_until(visual_cx, 120, 15, |_visual_cx| !captured.lock().is_empty()).await;

    let submissions = captured.lock().clone();
    assert_eq!(submissions.len(), 1);
    assert_eq!(submissions[0].text, "inspect @src/alpha.rs");
    assert_eq!(submissions[0].images.len(), 1);
    assert_eq!(submissions[0].images[0].media_type, "image/png");
    assert!(!submissions[0].images[0].base64_data.is_empty());
    assert_eq!(submissions[0].references.len(), 1);
    assert_eq!(submissions[0].references[0].relative_path, "src/alpha.rs");

    // Draft and attachment strip must be cleared after submit.
    assert_eq!(composer.read_with(visual_cx, |c, _| c.attachments_len()), 0);
    assert!(composer.read_with(visual_cx, |c, _| c.references().is_empty()));
}

#[gpui::test]
async fn composer_toolbar_positions_mode_left_and_model_with_effort_radio_group_right(
    cx: &mut TestAppContext,
) {
    init_test_app(cx);
    let dir = TempDir::new().expect("temp dir");
    let bridge = AppRuntime::open_in_memory(dir.path()).expect("open bridge");

    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);
    wait_for_runtime(&bridge, visual_cx).await;
    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(
                dir.path().to_string_lossy().to_string(),
                Some("ToolbarTest".to_string()),
                cx,
            )
            .expect("add workspace")
    });

    store.update(visual_cx, |store, cx| {
        store
            .create_chat(Some(ws.id.clone()), None, Some("Selectors".to_string()), cx)
            .expect("create chat");
    });

    visual_cx.run_until_parked();
    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });
    let config_events = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let events_sink = Arc::clone(&config_events);

    visual_cx.update(|_window, cx| {
        cx.subscribe(&composer, move |_composer, event: &ComposerEvent, _cx| {
            if let ComposerEvent::SetConfigOption { config_id, value } = event {
                events_sink.lock().push((config_id.clone(), value.clone()));
            }
        })
        .detach();
    });

    let mode_option = ChatConfigOption::select(
        "mode",
        "Mode",
        "default",
        vec![
            ConfigSelectOption::new("default", "Default"),
            ConfigSelectOption::new("auto", "Auto"),
        ],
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

    let effort_option = ChatConfigOption::select(
        "thought_level",
        "Reasoning",
        "medium",
        vec![
            ConfigSelectOption::new("low", "Low"),
            ConfigSelectOption::new("medium", "Medium"),
            ConfigSelectOption::new("high", "High"),
        ],
    );

    let base_slots = ViewSlots {
        phase: ChatPhase::Ready,
        config_options: vec![mode_option.clone(), model_option.clone(), effort_option],
        usage: Some(ContextUsage::new(24_000, 1_000_000)),
        ..ViewSlots::default()
    };

    let provider_id = ProviderId::from("antigravity");

    composer.update(visual_cx, |composer, cx| {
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

    visual_cx.run_until_parked();

    // Verify toolbar order: mode on left, model on right immediately left of context usage ring,
    // and no standalone effort dropdown in the toolbar.
    let mode_bounds = visual_cx
        .debug_bounds("composer-cfg-mode")
        .expect("mode selector bounds");
    let model_bounds = visual_cx
        .debug_bounds("composer-model-select")
        .expect("model selector bounds");
    let usage_bounds = visual_cx
        .debug_bounds("composer-context-usage")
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
        visual_cx
            .debug_bounds("composer-cfg-thought_level")
            .is_none(),
        "standalone effort selector must be removed from the toolbar"
    );

    // Open model popover and verify model list + horizontal reasoning radio group in footer.
    visual_cx.simulate_click(model_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    assert!(visual_cx.debug_bounds("composer-model-popover").is_some());
    assert!(
        visual_cx
            .debug_bounds("composer-model-options-footer")
            .is_some()
    );
    assert!(
        visual_cx
            .debug_bounds("segmented-pill:composer-extra-thought_level")
            .is_some(),
        "reasoning effort footer must render nmd_ui SegmentedControl with animated pill"
    );

    let low_bounds = visual_cx
        .debug_bounds("segmented-item:composer-extra-thought_level:0")
        .expect("low effort segment bounds");
    let med_bounds = visual_cx
        .debug_bounds("segmented-item:composer-extra-thought_level:1")
        .expect("medium effort segment bounds");
    let high_bounds = visual_cx
        .debug_bounds("segmented-item:composer-extra-thought_level:2")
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
    visual_cx.simulate_click(high_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();
    assert_eq!(
        config_events.lock().as_slice(),
        &[("thought_level".to_string(), "high".to_string())]
    );
    assert!(
        visual_cx.debug_bounds("composer-model-popover").is_some(),
        "selecting a reasoning effort option must keep the model popover open"
    );

    // Clicking a model option while extra options exist also keeps the popover open.
    click_debug(visual_cx, "composer-model-opt:gemini-4-flash");

    assert_eq!(
        config_events.lock().as_slice(),
        &[
            ("thought_level".to_string(), "high".to_string()),
            ("model".to_string(), "gemini-4-flash".to_string()),
        ]
    );
    assert!(
        visual_cx.debug_bounds("composer-model-popover").is_some(),
        "selecting a model with footer options present keeps popover open"
    );

    // Without extra options, the footer disappears and clicking a model closes the popover.
    let no_effort_slots = ViewSlots {
        phase: ChatPhase::Ready,
        config_options: vec![mode_option, model_option],
        usage: base_slots.usage,
        ..ViewSlots::default()
    };

    composer.update(visual_cx, |composer, cx| {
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

    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("composer-model-options-footer")
            .is_none(),
        "footer must hide when no extra options are present"
    );
}

#[gpui::test]
async fn composer_supports_images_false_blocks_images_but_allows_file_references(
    cx: &mut TestAppContext,
) {
    init_test_app(cx);
    let data_dir = TempDir::new().expect("data dir");
    let project_dir = TempDir::new().expect("project dir");
    fs::write(project_dir.path().join("shot.png"), TINY_PNG).expect("write png");
    fs::write(project_dir.path().join("notes.rs"), "pub fn note() {}\n").expect("write rs");
    let bridge = AppRuntime::open_in_memory(data_dir.path()).expect("open runtime");

    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);
    wait_for_runtime(&bridge, visual_cx).await;
    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(
                project_dir.path().to_string_lossy().to_string(),
                Some("ImageCapTest".to_string()),
                cx,
            )
            .expect("add workspace")
    });

    let _chat = store.update(visual_cx, |store, cx| {
        store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("No Images Chat".to_string()),
                cx,
            )
            .expect("create chat")
    });

    visual_cx.run_until_parked();
    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });
    let provider_id = store.read_with(visual_cx, |s, _| {
        s.providers().first().expect("provider").id.clone()
    });
    let errors: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let errors_clone = Arc::clone(&errors);

    let _sub = visual_cx.update(|_window, cx| {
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

    composer.update(visual_cx, |composer, cx| {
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

    visual_cx.run_until_parked();

    // Direct clipboard / byte image attachment is rejected with AttachmentError.
    composer.update(visual_cx, |composer, cx| {
        composer.attach_image_for_test(TINY_PNG.to_vec(), "image/png", cx);
    });
    visual_cx.run_until_parked();
    assert_eq!(composer.read_with(visual_cx, |c, _| c.attachments_len()), 0);
    assert_eq!(errors.lock().len(), 1);

    // Dropping an image file + a regular source file blocks the image but attaches the file reference.
    composer.update(visual_cx, |composer, cx| {
        composer.attach_paths_for_test(
            vec![
                project_dir.path().join("shot.png"),
                project_dir.path().join("notes.rs"),
            ],
            cx,
        );
    });

    wait_until(visual_cx, 80, 15, |visual_cx| {
        composer.read_with(visual_cx, |c, _| !c.references().is_empty()) && errors.lock().len() >= 2
    })
    .await;
    assert_eq!(composer.read_with(visual_cx, |c, _| c.attachments_len()), 0);
    assert_eq!(errors.lock().len(), 2);
    let refs = composer.read_with(visual_cx, |c, _| c.references().to_vec());
    assert_eq!(refs.len(), 1);
    assert_eq!(refs[0].relative_path, "notes.rs");
}

#[gpui::test]
async fn composer_model_picker_search_keyboard_nav_and_descriptions(cx: &mut TestAppContext) {
    init_test_app(cx);
    let data_dir = TempDir::new().expect("data dir");
    let project_dir = TempDir::new().expect("project dir");
    let bridge = AppRuntime::open_in_memory(data_dir.path()).expect("open runtime");

    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);
    wait_for_runtime(&bridge, visual_cx).await;
    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(
                project_dir.path().to_string_lossy().to_string(),
                Some("ModelPickerTest".to_string()),
                cx,
            )
            .expect("add workspace")
    });

    let _chat = store.update(visual_cx, |store, cx| {
        store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Model Search".to_string()),
                cx,
            )
            .expect("create chat")
    });

    visual_cx.run_until_parked();
    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });
    let provider_id = store.read_with(visual_cx, |s, _| {
        s.providers().first().expect("provider").id.clone()
    });
    let config_events: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let config_events_clone = Arc::clone(&config_events);

    let _sub = visual_cx.update(|_window, cx| {
        cx.subscribe(&composer, move |_composer, event, _cx| {
            if let ComposerEvent::SetConfigOption { config_id, value } = event {
                config_events_clone
                    .lock()
                    .push((config_id.clone(), value.clone()));
            }
        })
    });

    let seven_models = vec![
        ConfigSelectOption {
            value: "claude-opus-4".to_string(),
            name: "Claude Opus 4".to_string(),
            description: Some("Deep reasoning flagship".to_string()),
            is_custom: None,
            is_favorite: Some(true),
            is_elevated_permission: false,
        },
        ConfigSelectOption {
            value: "claude-sonnet-4".to_string(),
            name: "Claude Sonnet 4".to_string(),
            description: Some("Balanced coding workhorse".to_string()),
            is_custom: None,
            is_favorite: Some(true),
            is_elevated_permission: false,
        },
        ConfigSelectOption {
            value: "claude-haiku-4".to_string(),
            name: "Claude Haiku 4".to_string(),
            description: Some("Fast low-latency triage".to_string()),
            is_custom: None,
            is_favorite: Some(false),
            is_elevated_permission: false,
        },
        ConfigSelectOption {
            value: "gpt-5-codex".to_string(),
            name: "GPT-5 Codex".to_string(),
            description: Some("Autonomous repo refactoring".to_string()),
            is_custom: None,
            is_favorite: Some(false),
            is_elevated_permission: false,
        },
        ConfigSelectOption {
            value: "gemini-2-5-pro".to_string(),
            name: "Gemini 2.5 Pro".to_string(),
            description: Some("Long context analysis".to_string()),
            is_custom: None,
            is_favorite: Some(false),
            is_elevated_permission: false,
        },
        ConfigSelectOption {
            value: "gemini-2-5-flash".to_string(),
            name: "Gemini 2.5 Flash".to_string(),
            description: Some("Speed-optimized edits".to_string()),
            is_custom: None,
            is_favorite: Some(false),
            is_elevated_permission: false,
        },
        ConfigSelectOption {
            value: "custom-local-qwen".to_string(),
            name: "Local Qwen Coder".to_string(),
            description: Some("Offline quantized endpoint".to_string()),
            is_custom: Some(true),
            is_favorite: Some(false),
            is_elevated_permission: false,
        },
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

    composer.update(visual_cx, |composer, cx| {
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

    visual_cx.run_until_parked();
    click_debug_no_park(visual_cx, "composer-model-select");
    visual_cx.run_until_parked();
    assert!(visual_cx.debug_bounds("composer-model-popover").is_some());
    assert!(visual_cx.debug_bounds("composer-model-search").is_some());
    assert!(
        visual_cx
            .debug_bounds("composer-model-desc:claude-opus-4")
            .is_some(),
        "model description must render inside picker rows"
    );

    // Multi-term filter matching name + description narrows visible list.
    composer.update(visual_cx, |composer, cx| {
        composer
            .model_picker()
            .update(cx, |picker, cx| picker.set_search_query("gemini flash", cx));
    });

    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("composer-model-opt:gemini-2-5-flash")
            .is_some()
    );
    assert!(
        visual_cx
            .debug_bounds("composer-model-opt:claude-opus-4")
            .is_none()
    );

    // Unmatched query renders empty state.
    composer.update(visual_cx, |composer, cx| {
        composer.model_picker().update(cx, |picker, cx| {
            picker.set_search_query("nonexistent-xyz", cx)
        });
    });

    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("composer-model-search-empty")
            .is_some()
    );

    // Clear filter and use ArrowDown + Enter to pick the second model (Claude Sonnet 4).
    composer.update(visual_cx, |composer, cx| {
        composer
            .model_picker()
            .update(cx, |picker, cx| picker.set_search_query("", cx));
    });

    visual_cx.run_until_parked();
    visual_cx.simulate_keystrokes("down");
    visual_cx.run_until_parked();

    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c
            .model_picker()
            .read(cx)
            .highlight_index()),
        1
    );

    visual_cx.simulate_keystrokes("enter");
    visual_cx.run_until_parked();
    assert_eq!(
        config_events.lock().as_slice(),
        &[("model".to_string(), "claude-sonnet-4".to_string())]
    );
    assert!(!composer.read_with(visual_cx, |c, cx| c.model_picker().read(cx).is_open()));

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

    composer.update(visual_cx, |composer, cx| {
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

    visual_cx.run_until_parked();
    click_debug(visual_cx, "composer-model-select");
    assert!(visual_cx.debug_bounds("composer-model-popover").is_some());
    assert!(visual_cx.debug_bounds("composer-model-search").is_none());
    visual_cx.simulate_keystrokes("down down enter");
    visual_cx.run_until_parked();

    assert_eq!(
        config_events.lock().as_slice(),
        &[
            ("model".to_string(), "claude-sonnet-4".to_string()),
            ("model".to_string(), "claude-haiku-4".to_string()),
        ]
    );
    assert!(!composer.read_with(visual_cx, |c, cx| c.model_picker().read(cx).is_open()));
}

#[gpui::test]
async fn composer_builtin_slash_commands_reset_fork_resume_and_tab_complete(
    cx: &mut TestAppContext,
) {
    init_test_app(cx);
    let data_dir = TempDir::new().expect("data dir");
    let project_dir = TempDir::new().expect("project dir");
    let bridge = AppRuntime::open_in_memory(data_dir.path()).expect("open runtime");

    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);
    wait_for_runtime(&bridge, visual_cx).await;
    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(
                project_dir.path().to_string_lossy().to_string(),
                Some("SlashWorkspace".to_string()),
                cx,
            )
            .expect("add workspace")
    });

    let first_chat = store.update(visual_cx, |store, cx| {
        store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Original Thread".to_string()),
                cx,
            )
            .expect("create chat")
    });

    let second_chat = store.update(visual_cx, |store, cx| {
        store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Pinned Sibling".to_string()),
                cx,
            )
            .expect("create sibling chat")
    });

    // Focus back on `first_chat` so it sits at index 1 in the sidebar list.
    store.update(visual_cx, |store, cx| {
        store.select_chat(&first_chat.chat_id, cx);
    });
    visual_cx.run_until_parked();
    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    // 1. Blank session with zero agent commands shows built-in `/new`, `/clear`, `/fork`, `/resume`,
    //    `/import`, `/btw`, and `/side` with Built-in badges.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("/", window, cx);
    });
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("composer-completion-popup")
            .is_some()
    );
    assert_eq!(
        composer.read_with(visual_cx, |c, _| c.completion_item_count()),
        7
    );
    assert!(
        visual_cx
            .debug_bounds("completion-builtin-badge:new")
            .is_some()
    );
    assert!(
        visual_cx
            .debug_bounds("completion-builtin-badge:clear")
            .is_some()
    );
    assert!(
        visual_cx
            .debug_bounds("completion-builtin-badge:fork")
            .is_some()
    );
    assert!(
        visual_cx
            .debug_bounds("completion-builtin-badge:resume")
            .is_some()
    );
    assert!(
        visual_cx
            .debug_bounds("completion-builtin-badge:import")
            .is_some()
    );
    assert!(
        visual_cx
            .debug_bounds("completion-builtin-badge:btw")
            .is_some()
    );
    assert!(
        visual_cx
            .debug_bounds("completion-builtin-badge:side")
            .is_some()
    );

    // 2. Arrow down from `/new` to `/clear` and press Tab to complete text without executing.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.move_completion_for_test(1, cx);
        composer.complete_completion_for_test(window, cx);
    });
    visual_cx.run_until_parked();

    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "/clear"
    );
    assert_eq!(
        store.read_with(visual_cx, |s, _| s.active_chat_id().cloned()),
        Some(first_chat.chat_id.clone())
    );

    // 3. Resetting an empty chat with `/new` deletes the empty row and replaces it in place.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("/new", window, cx);
        composer.submit_current(window, cx);
    });
    visual_cx.run_until_parked();
    let after_empty_reset_id = store
        .read_with(visual_cx, |s, _| s.active_chat_id().cloned())
        .expect("active chat after empty /new");
    assert_ne!(after_empty_reset_id, first_chat.chat_id);
    let chat_ids_after_empty: Vec<ChatId> = store.read_with(visual_cx, |s, _| {
        s.chats().iter().map(|c| c.chat_id.clone()).collect()
    });

    assert_eq!(
        chat_ids_after_empty,
        vec![second_chat.chat_id.clone(), after_empty_reset_id.clone()],
        "reset must replace the conversation in place without shifting sidebar tab order"
    );

    let history_after_empty = bridge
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
    let provider_id = store.read_with(visual_cx, |s, _| {
        s.chats()
            .iter()
            .find(|c| c.chat_id == after_empty_reset_id)
            .expect("active chat")
            .provider_id
            .clone()
    });

    let save_ttl_task = store.update(visual_cx, |store, cx| {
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

    bridge.queue_pending_mode(&after_empty_reset_id, "plan".to_string());

    bridge.queue_pending_config_option(
        &after_empty_reset_id,
        "model".to_string(),
        "claude-sonnet-4".to_string(),
    );

    bridge.queue_pending_config_option(
        &after_empty_reset_id,
        "thought_level".to_string(),
        "high".to_string(),
    );

    store.update(visual_cx, |store, _| {
        store.ensure_chat_persisted(&after_empty_reset_id);
    });

    bridge
        .seed_transcript_for_test(
            &after_empty_reset_id,
            vec![TranscriptItem::UserMessage(Box::new(UserMessageItem {
                id: TranscriptItemId::from("u-reset-1"),
                turn: 1,
                text: "Keep this in history".to_string(),
                attachments: Vec::new(),
                references: None,
                created_at_ms: now_ms(),
            }))],
        )
        .await
        .expect("seed transcript");

    let expired_slots = ViewSlots {
        phase: ChatPhase::Ready,
        last_model_activity_at_ms: Some(now_ms().saturating_sub(10 * 60 * 1_000)),
        ..ViewSlots::default()
    };

    composer.update(visual_cx, |composer, cx| {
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

    visual_cx.run_until_parked();
    assert!(composer.read_with(visual_cx, |c, _| {
        c.is_cache_expired_banner_visible_for_test()
    }));

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("/clear", window, cx);
        composer.submit_current(window, cx);
    });
    visual_cx.run_until_parked();
    assert!(
        !view.read_with(visual_cx, |v, cx| v.overlays().read(cx).is_confirm_open()),
        "/clear must bypass prompt cache expiry confirmation modal"
    );

    let after_clear_id = store
        .read_with(visual_cx, |s, _| s.active_chat_id().cloned())
        .expect("active chat after /clear");
    assert_ne!(after_clear_id, after_empty_reset_id);
    assert_eq!(composer.read_with(visual_cx, |c, cx| c.draft_text(cx)), "");

    let inherited_pending = bridge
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

    let history = bridge
        .list_workspace_chat_history(&ws.id)
        .await
        .expect("workspace history after /clear");
    let closed_entry = history
        .iter()
        .find(|record| record.chat_id == after_empty_reset_id)
        .expect("non-empty cleared chat must be saved as Closed");
    assert_eq!(closed_entry.lifecycle, ChatLifecycle::Closed);

    // 5. `/resume` opens ResumeSessionDialog showing the closed conversation and restores it.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("/resume", window, cx);
        composer.submit_current(window, cx);
    });
    visual_cx.run_until_parked();
    assert!(view.read_with(visual_cx, |v, cx| {
        v.overlays().read(cx).is_resume_session_open()
    }));
    assert!(visual_cx.debug_bounds("resume-session-modal").is_some());

    let resume_dialog = view.read_with(visual_cx, |v, _| v.resume_session_dialog().clone());
    resume_dialog.update_in(visual_cx, |dialog, window, cx| {
        dialog.set_query_for_test("Important History", window, cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            resume_dialog.read_with(vcx, |d, cx| d.match_count(cx) == 1)
        })
        .await,
        "resume dialog should load closed conversation asynchronously"
    );

    assert_eq!(
        resume_dialog.read_with(visual_cx, |d, cx| d.match_count(cx)),
        1
    );
    resume_dialog.update(visual_cx, |dialog, cx| {
        dialog.activate_selected(cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            store.read_with(vcx, |s, _| s.active_chat_id().cloned())
                == Some(after_empty_reset_id.clone())
        })
        .await,
        "activating resume entry should reopen closed conversation"
    );

    assert!(!view.read_with(visual_cx, |v, cx| {
        v.overlays().read(cx).is_resume_session_open()
    }));
    assert_eq!(
        store.read_with(visual_cx, |s, _| s.active_chat_id().cloned()),
        Some(after_empty_reset_id.clone())
    );
    assert_eq!(
        store.read_with(visual_cx, |s, _| {
            s.chats()
                .iter()
                .map(|c| c.chat_id.clone())
                .collect::<Vec<_>>()
        }),
        vec![second_chat.chat_id.clone(), after_empty_reset_id.clone()],
        "/resume from an empty tab must replace that tab in place without creating an extra tab"
    );

    // 6. `/fork` branches the active conversation into a new tab.
    let count_before_fork = store.read_with(visual_cx, |s, _| s.chats().len());
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("/fork", window, cx);
        composer.submit_current(window, cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            store.read_with(vcx, |s, _| s.chats().len() == count_before_fork + 1)
        })
        .await,
        "/fork should asynchronously branch active conversation into new tab"
    );

    let forked_id = store
        .read_with(visual_cx, |s, _| s.active_chat_id().cloned())
        .expect("forked active chat");
    assert_ne!(forked_id, after_empty_reset_id);
    assert_eq!(
        store.read_with(visual_cx, |s, _| s.chats().len()),
        count_before_fork + 1
    );
}

#[gpui::test]
async fn resume_command_replaces_empty_tab_in_place_and_keeps_non_empty_tab(
    cx: &mut TestAppContext,
) {
    init_test_app(cx);
    let data_dir = TempDir::new().expect("data dir");
    let project_dir = TempDir::new().expect("project dir");
    let bridge = AppRuntime::open_in_memory(data_dir.path()).expect("open runtime");

    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);
    wait_for_runtime(&bridge, visual_cx).await;
    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(
                project_dir.path().to_string_lossy().to_string(),
                Some("ResumeInPlace".to_string()),
                cx,
            )
            .expect("add workspace")
    });

    // Seed two closed historical conversations in SQLite.
    let closed_first = store.update(visual_cx, |store, cx| {
        store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Saved Middle Target".to_string()),
                cx,
            )
            .expect("create first historical chat")
    });

    let closed_second = store.update(visual_cx, |store, cx| {
        store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Second Saved History".to_string()),
                cx,
            )
            .expect("create second historical chat")
    });

    for (idx, chat) in [&closed_first, &closed_second].iter().enumerate() {
        let chat_id = chat.chat_id.clone();
        store.update(visual_cx, |store, _| {
            store.ensure_chat_persisted(&chat_id);
        });

        bridge
            .seed_transcript_for_test(
                &chat_id,
                vec![TranscriptItem::UserMessage(Box::new(UserMessageItem {
                    id: TranscriptItemId::from(format!("u-hist-{idx}")),
                    turn: 1,
                    text: format!("Historical message {idx}"),
                    attachments: Vec::new(),
                    references: None,
                    created_at_ms: now_ms(),
                }))],
            )
            .await
            .expect("seed historical transcript");

        store.update(visual_cx, |store, cx| {
            store
                .close_chat_tab(&chat_id, cx)
                .expect("close historical chat");
        });
    }

    // Create 3 open tabs: [tab_top, empty_mid, tab_bottom].
    let tab_bottom = store.update(visual_cx, |store, cx| {
        store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Bottom Open Chat".to_string()),
                cx,
            )
            .expect("create bottom tab")
    });

    store.update(visual_cx, |store, _| {
        store.ensure_chat_persisted(&tab_bottom.chat_id);
    });

    let empty_mid = store.update(visual_cx, |store, cx| {
        store
            .create_chat(Some(ws.id.clone()), None, None, cx)
            .expect("create middle empty tab")
    });

    let tab_top = store.update(visual_cx, |store, cx| {
        store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Top Open Chat".to_string()),
                cx,
            )
            .expect("create top tab")
    });

    store.update(visual_cx, |store, cx| {
        store.select_chat(&empty_mid.chat_id, cx);
    });
    visual_cx.run_until_parked();

    assert_eq!(
        store.read_with(visual_cx, |s, _| {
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

    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });
    let resume_dialog = view.read_with(visual_cx, |v, _| v.resume_session_dialog().clone());

    // 1. `/resume` in empty middle tab replaces `empty_mid` at exact index 1 and deletes it from DB.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("/resume", window, cx);
        composer.submit_current(window, cx);
    });
    visual_cx.run_until_parked();
    resume_dialog.update_in(visual_cx, |dialog, window, cx| {
        dialog.set_query_for_test("Saved Middle Target", window, cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            resume_dialog.read_with(vcx, |d, cx| d.match_count(cx) == 1)
        })
        .await,
        "resume dialog must list Saved Middle Target"
    );

    resume_dialog.update(visual_cx, |dialog, cx| {
        dialog.activate_selected(cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            store.read_with(vcx, |s, _| s.active_chat_id().cloned())
                == Some(closed_first.chat_id.clone())
        })
        .await,
        "activating Saved Middle Target must open it"
    );

    assert_eq!(
        store.read_with(visual_cx, |s, _| {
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

    let history_after_replace = bridge
        .list_workspace_chat_history(&ws.id)
        .await
        .expect("workspace history after in-place resume");

    assert!(
        !history_after_replace
            .iter()
            .any(|record| record.chat_id == empty_mid.chat_id),
        "replaced empty chat must not remain as a stray history entry in SQLite"
    );

    // 2. `/resume` from a non-empty chat (`closed_first`, which has persisted transcript items)
    //    must open `closed_second` in a NEW tab without closing `closed_first`.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("/resume", window, cx);
        composer.submit_current(window, cx);
    });
    visual_cx.run_until_parked();
    resume_dialog.update_in(visual_cx, |dialog, window, cx| {
        dialog.set_query_for_test("Second Saved History", window, cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            resume_dialog.read_with(vcx, |d, cx| d.match_count(cx) == 1)
        })
        .await,
        "resume dialog must list Second Saved History"
    );

    resume_dialog.update(visual_cx, |dialog, cx| {
        dialog.activate_selected(cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            store.read_with(vcx, |s, _| s.active_chat_id().cloned())
                == Some(closed_second.chat_id.clone())
        })
        .await,
        "activating Second Saved History must open it"
    );

    assert_eq!(
        store.read_with(visual_cx, |s, _| s.chats().len()),
        4,
        "/resume from a non-empty chat must open a new tab instead of replacing the current tab"
    );
    assert!(
        store.read_with(visual_cx, |s, _| s.has_open_chat(&closed_first.chat_id)),
        "non-empty source chat must remain open"
    );

    // 3. `/resume` from a fresh empty tab targeting an ALREADY-OPEN chat switches to it
    //    and discards the empty tab instead of leaving it behind.
    let empty_for_existing = store.update(visual_cx, |store, cx| {
        store
            .create_chat(Some(ws.id.clone()), None, None, cx)
            .expect("create empty tab for already-open target")
    });

    visual_cx.run_until_parked();
    assert_eq!(store.read_with(visual_cx, |s, _| s.chats().len()), 5);
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("/resume", window, cx);
        composer.submit_current(window, cx);
    });
    visual_cx.run_until_parked();
    resume_dialog.update_in(visual_cx, |dialog, window, cx| {
        dialog.set_query_for_test("Bottom Open Chat", window, cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            resume_dialog.read_with(vcx, |d, cx| d.match_count(cx) == 1)
        })
        .await,
        "resume dialog must list Bottom Open Chat"
    );

    resume_dialog.update(visual_cx, |dialog, cx| {
        dialog.activate_selected(cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            store.read_with(vcx, |s, _| {
                s.active_chat_id().cloned() == Some(tab_bottom.chat_id.clone())
                    && !s.has_open_chat(&empty_for_existing.chat_id)
            })
        })
        .await,
        "resuming an already-open chat from an empty tab must switch to it and discard the empty tab"
    );

    assert_eq!(store.read_with(visual_cx, |s, _| s.chats().len()), 4);

    // 4. Selecting the empty tab itself in `/resume` must keep it open and active.
    let empty_self = store.update(visual_cx, |store, cx| {
        store
            .create_chat(Some(ws.id.clone()), None, None, cx)
            .expect("create empty tab for self-select")
    });

    let self_task = store.update(visual_cx, |store, cx| {
        store.reopen_chat_from_history_replacing_empty(
            &empty_self.chat_id,
            Some(&empty_self.chat_id),
            cx,
        )
    });
    self_task.await.expect("self resume succeeds");

    assert_eq!(
        store.read_with(visual_cx, |s, _| s.active_chat_id().cloned()),
        Some(empty_self.chat_id.clone())
    );
    assert!(store.read_with(visual_cx, |s, _| s.has_open_chat(&empty_self.chat_id)));
}

#[gpui::test]
async fn codex_skill_completion_slash_merge_toggle_and_prestart_cache(cx: &mut TestAppContext) {
    init_test_app(cx);
    let data_dir = TempDir::new().expect("temp data dir");
    let project_dir = TempDir::new().expect("temp project dir");
    let bridge = AppRuntime::open_in_memory(data_dir.path()).expect("open runtime");

    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);
    wait_for_runtime(&bridge, visual_cx).await;
    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(
                project_dir.path().to_string_lossy().to_string(),
                Some("CodexSkillsWorkspace".to_string()),
                cx,
            )
            .expect("add workspace")
    });

    let chat = store.update(visual_cx, |store, cx| {
        store
            .create_chat(
                Some(ws.id.clone()),
                Some(ProviderId::from("codex")),
                Some("Codex Session".to_string()),
                cx,
            )
            .expect("create codex chat")
    });

    visual_cx.run_until_parked();

    let (chat_view, composer) = view.read_with(visual_cx, |v, cx| {
        let ws_view = v.workspace_view().read(cx);
        (
            ws_view.active_chat_view().expect("chat view"),
            ws_view.composer_view().clone(),
        )
    });

    // Inject a command with argument_hint and a Codex skill into the active chat slots.
    chat_view.update(visual_cx, |pane, cx| {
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

    visual_cx.run_until_parked();

    // 1. Default (`codex_merge_skills_in_slash == false`): `/` hides Codex skills and shows hints.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("/", window, cx);
    });
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("completion-arg-hint:review")
            .is_some(),
        "argument_hint should render next to /review"
    );
    assert!(
        visual_cx
            .debug_bounds("completion-skill-badge:review-pr")
            .is_none(),
        "Codex skills must stay hidden from / menu by default"
    );

    // 2. Native `$` trigger inline shows Codex skills and replaces `$rev` with `$review-pr `.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Please run $rev", window, cx);
    });
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("completion-skill-badge:review-pr")
            .is_some(),
        "inline $ trigger should show Codex skill row with Skill badge"
    );

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.confirm_completion_for_test(window, cx);
    });
    visual_cx.run_until_parked();

    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "Please run $review-pr "
    );
    assert!(
        visual_cx
            .debug_bounds("composer-completion-popup")
            .is_none()
    );

    // Numeric currency and unmatched env-var names must not trap Enter with a skill popup.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Budget is $100", window, cx);
    });
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("composer-completion-popup")
            .is_none()
    );

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Check $UNKNOWN_VAR", window, cx);
    });
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("composer-completion-popup")
            .is_none()
    );

    // 3. Toggling `codex_merge_skills_in_slash` live updates open `/` popup and inserts `$skill `.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("/", window, cx);
    });
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("completion-skill-badge:review-pr")
            .is_none()
    );

    store.update(visual_cx, |store, cx| {
        store.patch_preferences(
            AppPreferencesPatch {
                merge_provider_skills_in_slash: Some(true),
                ..AppPreferencesPatch::default()
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("completion-skill-badge:review-pr")
            .is_some(),
        "enabling merge toggle must immediately expose Codex skills in open / popup"
    );

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("/review-p", window, cx);
    });
    visual_cx.run_until_parked();
    assert_eq!(
        composer.read_with(visual_cx, |c, _| c.completion_item_count()),
        1
    );
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.confirm_completion_for_test(window, cx);
    });
    visual_cx.run_until_parked();

    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "$review-pr ",
        "selecting a Codex skill from / menu must insert native $skill-name syntax"
    );

    // 4. Fresh prestart Codex tab in the same workspace inherits cached commands and skills.
    let _fresh_chat = store.update(visual_cx, |store, cx| {
        store
            .create_chat(
                Some(ws.id.clone()),
                Some(ProviderId::from("codex")),
                Some("Fresh Prestart Codex".to_string()),
                cx,
            )
            .expect("create fresh codex chat")
    });

    visual_cx.run_until_parked();
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("$", window, cx);
    });
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("completion-skill-badge:review-pr")
            .is_some(),
        "fresh prestart tab must expose cached workspace skills before starting agent"
    );
}

#[gpui::test]
async fn composer_isolates_draft_state_per_chat_tab_and_prunes_closed_tabs(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");
    init_test_app(cx);
    let (view, visual_cx) = mount_main_view(bridge, cx);

    let store = view.read_with(visual_cx, |main_view, _| main_view.state().clone());

    let (ws_id, chat_a, chat_b) = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/draft-iso-repo".to_string(),
                Some("DraftIso".to_string()),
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

        (ws.id, a, b)
    });

    visual_cx.run_until_parked();
    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    // Populate Tab A with text, an image attachment, and a file reference.
    composer.update_in(visual_cx, |composer, window, cx| {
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

    visual_cx.run_until_parked();
    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "Unsent draft for Tab A"
    );
    assert_eq!(composer.read_with(visual_cx, |c, _| c.attachments_len()), 1);
    assert_eq!(
        composer.read_with(visual_cx, |c, _| c.references().len()),
        1
    );

    // Switching to Tab B must clear the visible composer instead of leaking Tab A's draft.
    store.update(visual_cx, |store, cx| {
        store.select_chat(&chat_b.chat_id, cx);
    });
    visual_cx.run_until_parked();
    assert_eq!(composer.read_with(visual_cx, |c, cx| c.draft_text(cx)), "");
    assert_eq!(composer.read_with(visual_cx, |c, _| c.attachments_len()), 0);
    assert_eq!(
        composer.read_with(visual_cx, |c, _| c.references().len()),
        0
    );

    // Type an independent draft in Tab B and switch back to Tab A.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Tab B work in progress", window, cx);
    });
    visual_cx.run_until_parked();
    store.update(visual_cx, |store, cx| {
        store.select_chat(&chat_a.chat_id, cx);
    });
    visual_cx.run_until_parked();

    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "Unsent draft for Tab A"
    );
    assert_eq!(composer.read_with(visual_cx, |c, _| c.attachments_len()), 1);
    assert_eq!(
        composer.read_with(visual_cx, |c, _| c.references().len()),
        1
    );

    // Switching back to Tab B restores Tab B's draft without attachments from Tab A.
    store.update(visual_cx, |store, cx| {
        store.select_chat(&chat_b.chat_id, cx);
    });
    visual_cx.run_until_parked();

    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "Tab B work in progress"
    );
    assert_eq!(composer.read_with(visual_cx, |c, _| c.attachments_len()), 0);
    assert_eq!(
        composer.read_with(visual_cx, |c, _| c.references().len()),
        0
    );

    // Hibernating and resuming Tab B preserves its unsent draft.
    store.update(visual_cx, |store, cx| {
        store.hibernate_chat(&chat_b.chat_id, cx);
    });
    visual_cx.run_until_parked();
    assert_eq!(composer.read_with(visual_cx, |c, cx| c.draft_text(cx)), "");

    store.update(visual_cx, |store, cx| {
        store.resume_chat(&chat_b.chat_id, cx);
    });
    visual_cx.run_until_parked();
    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "Tab B work in progress"
    );

    // Creating a new tab starts empty while keeping Tab B's draft saved.
    let chat_c = store.update(visual_cx, |store, cx| {
        store
            .create_chat(Some(ws_id), None, Some("Tab C".to_string()), cx)
            .expect("create chat C")
    });

    visual_cx.run_until_parked();
    assert_eq!(
        store.read_with(visual_cx, |s, _| s.active_chat_id().cloned()),
        Some(chat_c.chat_id)
    );
    assert_eq!(composer.read_with(visual_cx, |c, cx| c.draft_text(cx)), "");

    // Closing background Tab A immediately prunes its saved draft while keeping Tab B's draft.
    assert_eq!(
        composer.read_with(visual_cx, |c, _| c.saved_draft_count()),
        2
    );

    store.update(visual_cx, |store, cx| {
        store
            .close_chat_tab(&chat_a.chat_id, cx)
            .expect("close tab A");
    });

    visual_cx.run_until_parked();
    assert_eq!(
        composer.read_with(visual_cx, |c, _| c.saved_draft_count()),
        1
    );

    // Closing Tab B as well leaves no stale saved drafts.
    store.update(visual_cx, |store, cx| {
        store
            .close_chat_tab(&chat_b.chat_id, cx)
            .expect("close tab B");
    });

    visual_cx.run_until_parked();
    assert_eq!(
        composer.read_with(visual_cx, |c, _| c.saved_draft_count()),
        0
    );
}

#[gpui::test]
async fn composer_focuses_on_chat_click_and_tab_switch(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");
    init_test_app(cx);
    let (view, visual_cx) = mount_main_view(bridge, cx);

    let store = view.read_with(visual_cx, |main_view, _| main_view.state().clone());

    let (chat_a, chat_b) = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/focus-flow-repo".to_string(),
                Some("FocusFlow".to_string()),
                cx,
            )
            .expect("add workspace");

        let a = store
            .create_chat(Some(ws.id.clone()), None, Some("Tab A".to_string()), cx)
            .expect("create chat A");
        let b = store
            .create_chat(Some(ws.id), None, Some("Tab B".to_string()), cx)
            .expect("create chat B");

        (a, b)
    });

    visual_cx.run_until_parked();
    let composer_handle = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_focus_handle(cx)
    });
    let root_handle = view.read_with(visual_cx, |v, cx| v.focus_handle(cx));

    // 1. Creating and activating Tab B must focus the composer input.
    assert!(
        visual_cx.update(|window, _| composer_handle.is_focused(window)),
        "activating a new chat tab must focus the composer input"
    );

    // 2. Move focus away, then click inside empty chat content area -> focus returns to composer.
    visual_cx.update(|window, cx| {
        window.focus(&root_handle, cx);
    });
    visual_cx.run_until_parked();
    assert!(!visual_cx.update(|window, _| composer_handle.is_focused(window)));
    let viewport = visual_cx.update(|window, _| window.viewport_size());
    let chat_center = point(viewport.width * 0.65, viewport.height * 0.35);
    visual_cx.simulate_click(chat_center, Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        visual_cx.update(|window, _| composer_handle.is_focused(window)),
        "clicking inside an empty chat view must focus the composer input"
    );

    // 3. Move focus away, then switch tabs to Tab A -> composer input receives focus.
    visual_cx.update(|window, cx| {
        window.focus(&root_handle, cx);
    });
    visual_cx.run_until_parked();
    assert!(!visual_cx.update(|window, _| composer_handle.is_focused(window)));

    store.update(visual_cx, |store, cx| {
        store.select_chat(&chat_a.chat_id, cx);
    });
    visual_cx.run_until_parked();
    assert!(
        visual_cx.update(|window, _| composer_handle.is_focused(window)),
        "switching to another chat tab must focus the composer input"
    );

    // 4. Populate Tab A with transcript rows, drag-select text (ChatView keeps focus for Cmd/Ctrl+C),
    //    then single-click anywhere in the transcript -> focus returns to composer input.
    let chat_view = view
        .read_with(visual_cx, |v, cx| {
            v.workspace_view().read(cx).active_chat_view()
        })
        .expect("active chat view");

    chat_view.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(
            ChatSnapshot {
                chat_id: chat_a.chat_id.clone(),
                cursor: ViewCursor {
                    revision: 1,
                    start_index: 0,
                    end_index: 2,
                    total_items: 2,
                },
                items: vec![
                    TranscriptItem::UserMessage(Box::new(UserMessageItem {
                        id: TranscriptItemId::from("focus-u1"),
                        turn: 1,
                        text: "Check focus behavior".to_string(),
                        attachments: Vec::new(),
                        references: None,
                        created_at_ms: 1_750_000_000_000,
                    })),
                    TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
                        id: TranscriptItemId::from("focus-a1"),
                        turn: 1,
                        text: "Selectable reply line for verifying click focus.".to_string(),
                        images: None,
                        async_questions: None,
                        streaming: false,
                        created_at_ms: 1_750_000_001_000,
                    })),
                ],
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    title: "Tab A".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();
    let reply_bounds = chat_view
        .read_with(visual_cx, |pane, _| pane.segment_bounds(1, 0))
        .expect("reply segment bounds");
    let drag_start = point(reply_bounds.left() + px(2.0), reply_bounds.center().y);
    let drag_end = point(reply_bounds.right() - px(2.0), reply_bounds.center().y);
    visual_cx.simulate_mouse_down(drag_start, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_move(drag_end, Some(MouseButton::Left), Modifiers::none());
    visual_cx.simulate_mouse_up(drag_end, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    let chat_focus_handle = chat_view.read_with(visual_cx, |pane, cx| pane.focus_handle(cx));
    assert!(
        visual_cx.update(|window, _| chat_focus_handle.is_focused(window)),
        "drag-selecting text must keep ChatView focused so copy shortcuts work"
    );

    // Single-clicking on the message clears selection and returns focus to composer.
    visual_cx.simulate_click(reply_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();
    assert!(
        visual_cx.update(|window, _| composer_handle.is_focused(window)),
        "single-clicking in the transcript area must return focus to composer input"
    );

    // 5. Hibernating Tab B, switching to it, and resuming it focuses composer input.
    store.update(visual_cx, |store, cx| {
        store.hibernate_chat(&chat_b.chat_id, cx);
        store.select_chat(&chat_b.chat_id, cx);
    });
    visual_cx.run_until_parked();
    visual_cx.update(|window, cx| {
        window.focus(&root_handle, cx);
    });
    store.update(visual_cx, |store, cx| {
        store.resume_chat(&chat_b.chat_id, cx);
    });
    visual_cx.run_until_parked();

    assert!(
        visual_cx.update(|window, _| composer_handle.is_focused(window)),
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
    init_test_app(cx);
    let data_dir = TempDir::new().expect("data dir");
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
    let bridge = AppRuntime::open_in_memory(data_dir.path()).expect("open runtime");

    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);
    wait_for_runtime(&bridge, visual_cx).await;
    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(
                project_dir.path().to_string_lossy().to_string(),
                Some("Paste Repo".to_string()),
                cx,
            )
            .expect("add workspace")
    });

    let _chat_id = store.update(visual_cx, |store, cx| {
        store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Clipboard Paste Test".to_string()),
                cx,
            )
            .expect("create chat")
    });

    visual_cx.run_until_parked();
    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });
    let errors: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let errors_clone = Arc::clone(&errors);

    let _sub = visual_cx.update(|_window, cx| {
        cx.subscribe(&composer, move |_composer, event, _cx| {
            if let ComposerEvent::AttachmentError { title, .. } = event {
                errors_clone.lock().push(title.to_string());
            }
        })
    });

    composer.update_in(visual_cx, |composer, window, cx| {
        window.focus(&composer.input_focus_handle(cx), cx);
    });
    visual_cx.run_until_parked();

    // 1. Pasting raw BMP screenshot bytes (Windows CF_DIB fallback) transcodes to PNG without error.
    let clipboard_bmp = make_solid_image_bytes(6, 6, [200, 100, 50, 255], RasterImageFormat::Bmp);

    visual_cx.write_to_clipboard(ClipboardItem {
        entries: vec![
            ClipboardEntry::String(ClipboardString::new("https://example.com/shot".to_string())),
            ClipboardEntry::Image(Image::from_bytes(ImageFormat::Bmp, clipboard_bmp)),
        ],
    });

    visual_cx.dispatch_action(EditPaste);

    assert!(
        pump_until(visual_cx, |vcx| {
            composer.read_with(vcx, |c, _| c.attachments_len()) == 1
        })
        .await,
        "BMP clipboard image must transcode and attach"
    );
    assert!(errors.lock().is_empty(), "BMP paste must not emit errors");
    assert_eq!(composer.read_with(visual_cx, |c, cx| c.draft_text(cx)), "");
    assert!(visual_cx.debug_bounds("composer-att-thumb:0").is_some());

    // 2. Multi-entry clipboard (ExternalPaths + preview Image + String, like PixPin or Finder)
    //    must attach ExternalPaths exclusively without duplicating the preview or pasting text.
    let preview_bmp = make_solid_image_bytes(3, 3, [90, 80, 70, 255], RasterImageFormat::Bmp);

    visual_cx.write_to_clipboard(ClipboardItem {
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

    visual_cx.dispatch_action(EditPaste);

    assert!(
        pump_until(visual_cx, |vcx| {
            composer.read_with(vcx, |c, _| c.attachments_len()) == 3
                && composer.read_with(vcx, |c, _| c.references().len()) == 3
        })
        .await,
        "ExternalPaths paste must attach raster images and file/dir references without duplicating preview"
    );
    assert!(errors.lock().is_empty(), "mixed file paste must not error");
    assert_eq!(composer.read_with(visual_cx, |c, cx| c.draft_text(cx)), "");
    assert!(visual_cx.debug_bounds("composer-ref-chip:0").is_some());
    let refs = composer.read_with(visual_cx, |c, _| c.references().to_vec());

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
    visual_cx.write_to_clipboard(ClipboardItem::new_string(
        "inspect pasted files".to_string(),
    ));
    visual_cx.dispatch_action(EditPaste);
    visual_cx.run_until_parked();
    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "inspect pasted files"
    );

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

    visual_cx.write_to_clipboard(ClipboardItem {
        entries: vec![ClipboardEntry::ExternalPaths(ExternalPaths(
            overflow_paths.into(),
        ))],
    });

    visual_cx.dispatch_action(EditPaste);

    assert!(
        pump_until(visual_cx, |vcx| {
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

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.clear_draft(window, cx);
        composer.attach_paths_for_test(vec![stale_img, stale_rs], cx);
        composer.clear_draft(window, cx);
    });

    for _ in 0..20 {
        visual_cx.run_until_parked();
        visual_cx
            .background_executor
            .timer(Duration::from_millis(10))
            .await;
    }

    assert_eq!(
        composer.read_with(visual_cx, |c, _| c.attachments_len()),
        0,
        "stale async image from cleared draft must not attach"
    );
    assert!(
        composer.read_with(visual_cx, |c, _| c.references().is_empty()),
        "stale async file ref from cleared draft must not attach"
    );
}

#[gpui::test]
async fn clicking_composer_send_and_stop_buttons_preserve_focus_and_sibling_caches(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");
    init_test_app(cx);
    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);

    let store = view.read_with(visual_cx, |main_view, _| main_view.state().clone());

    let chat = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace("/tmp/click-repo".to_string(), Some("Click".to_string()), cx)
            .expect("add workspace");
        store
            .create_chat(Some(ws.id), None, Some("Click Chat".to_string()), cx)
            .expect("create chat")
    });

    visual_cx.run_until_parked();
    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });
    let input_focus = composer.read_with(visual_cx, |c, cx| c.input_focus_handle(cx));

    visual_cx.update(|window, cx| {
        window.focus(&input_focus, cx);
        composer.update(cx, |composer, cx| {
            composer.set_draft_text("Hello click", window, cx);
        });
    });

    visual_cx.run_until_parked();
    let send_bounds = visual_cx
        .debug_bounds("composer-send-btn")
        .expect("composer-send-btn rendered");
    visual_cx.simulate_mouse_move(send_bounds.center(), None, Modifiers::none());
    visual_cx.run_until_parked();
    let is_input_focused =
        |vcx: &mut VisualTestContext| vcx.update(|window, _| input_focus.is_focused(window));

    let read_counts = |vcx: &mut VisualTestContext| {
        view.read_with(vcx, |v, cx| {
            let ws_view = v.workspace_view().read(cx);
            let chat_view = ws_view
                .active_chat_view()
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

    assert!(is_input_focused(visual_cx));
    let (topbar_0, sidebar_0, chat_0, composer_0, status_0) = read_counts(visual_cx);
    visual_cx.simulate_mouse_down(send_bounds.center(), MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        is_input_focused(visual_cx),
        "MouseDown on Send must not steal focus from the composer input"
    );
    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "Hello click",
        "Send must trigger on MouseUp, not MouseDown"
    );

    let (topbar_1, sidebar_1, chat_1, composer_1, status_1) = read_counts(visual_cx);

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

    visual_cx.simulate_mouse_up(send_bounds.center(), MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        is_input_focused(visual_cx),
        "MouseUp on Send must keep focus on the composer input"
    );

    let (topbar_2, _sidebar_2, _chat_2, composer_2, status_2) = read_counts(visual_cx);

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
    bridge.flush_db().await;
    visual_cx.run_until_parked();

    visual_cx.update(|window, cx| {
        composer.update(cx, |composer, cx| {
            composer.clear_draft(window, cx);
        });
    });

    let chat_view = view.read_with(visual_cx, |v, cx| {
        v.workspace_view()
            .read(cx)
            .active_chat_view()
            .expect("active chat pane mounted")
    });

    chat_view.update(visual_cx, |pane, cx| {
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

    visual_cx.run_until_parked();
    let stop_bounds = visual_cx
        .debug_bounds("composer-stop-btn")
        .expect("composer-stop-btn rendered");
    visual_cx.simulate_mouse_move(stop_bounds.center(), None, Modifiers::none());
    visual_cx.run_until_parked();
    let (topbar_s0, sidebar_s0, chat_s0, composer_s0, status_s0) = read_counts(visual_cx);
    visual_cx.simulate_mouse_down(stop_bounds.center(), MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        is_input_focused(visual_cx),
        "MouseDown on Stop must not steal focus from the composer input"
    );

    let (topbar_s1, sidebar_s1, chat_s1, composer_s1, status_s1) = read_counts(visual_cx);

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

    visual_cx.simulate_mouse_up(stop_bounds.center(), MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    assert!(
        is_input_focused(visual_cx),
        "MouseUp on Stop must keep focus on the composer input"
    );

    let (topbar_s2, sidebar_s2, _chat_s2, composer_s2, status_s2) = read_counts(visual_cx);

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
                ChatConfigOption::select(
                    "mode",
                    "Mode",
                    "auto",
                    vec![ConfigSelectOption::new("auto", "Auto")],
                ),
                ChatConfigOption::select(
                    "model",
                    "Model",
                    self.current_model.lock().clone(),
                    self.models.clone(),
                ),
                ChatConfigOption::select(
                    "thought_level",
                    "Effort",
                    self.current_effort.lock().clone(),
                    vec![
                        ConfigSelectOption::new("low", "Low"),
                        ConfigSelectOption::new("high", "High"),
                    ],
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

    init_test_app(cx);
    let data_dir = TempDir::new().expect("data dir");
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
    let bridge = AppRuntime::open_in_memory_with_factory(data_dir.path(), Some(factory))
        .expect("open runtime with factory");
    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);

    assert!(
        pump_until(visual_cx, |_| bridge.chat_runtime().is_some()).await,
        "runtime must initialize"
    );

    let store = view.read_with(visual_cx, |v, _| v.state().clone());
    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    // Configure Custom API endpoint & key on Codex, create chat on default Antigravity,
    // then switch the dormant chat to Codex before starting the harness.
    let (save_codex_task, chat_id) = store.update(visual_cx, |s, cx| {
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

    visual_cx.run_until_parked();
    store.update(visual_cx, |s, cx| {
        s.switch_chat_provider(&chat_id, &ProviderId::from("codex"), cx)
            .expect("switch dormant chat to codex");
    });
    visual_cx.run_until_parked();

    // Send Turn 1 to start the Codex harness.
    composer.update(visual_cx, |_c, cx| {
        cx.emit(ComposerEvent::SubmitPrompt {
            text: "turn 1".to_string(),
            attachments: Vec::new(),
            references: Vec::new(),
            steer: false,
        });
    });

    assert!(
        pump_until(visual_cx, |_| prompt_models.lock().len() == 1).await,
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
    click_debug(visual_cx, "composer-model-select");
    assert!(visual_cx.debug_bounds("composer-model-search").is_some());
    click_debug_no_park(visual_cx, "composer-model-opt:model-2");

    assert!(
        pump_until(visual_cx, |vcx| {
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
    composer.update(visual_cx, |_c, cx| {
        cx.emit(ComposerEvent::SubmitPrompt {
            text: "turn 2".to_string(),
            attachments: Vec::new(),
            references: Vec::new(),
            steer: false,
        });
    });

    assert!(
        pump_until(visual_cx, |_| prompt_models.lock().len() == 2).await,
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
    use nmd_protocol::chat::{
        ChatSessionStats, ContextComposition, ContextSegment, ContextUsageScope, ScopedTokenUsage,
        TokenUsageBreakdown,
    };

    init_test_app(cx);
    let dir = TempDir::new().expect("temp dir");
    let bridge = AppRuntime::open_in_memory(dir.path()).expect("open bridge");
    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);
    wait_for_runtime(&bridge, visual_cx).await;
    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let ws = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(
                dir.path().to_string_lossy().to_string(),
                Some("ContextUsageTest".to_string()),
                cx,
            )
            .expect("add workspace")
    });

    let chat_a = store.update(visual_cx, |store, cx| {
        store
            .create_chat(Some(ws.id.clone()), None, Some("Chat A".to_string()), cx)
            .expect("create chat A")
    });

    visual_cx.run_until_parked();
    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });
    let popover = composer.read_with(visual_cx, |c, _| c.context_usage_popover_for_test());
    let provider_id = ProviderId::from("claude");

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

    composer.update(visual_cx, |composer, cx| {
        composer.sync_session(
            ComposerSessionState::from_slots(
                Some(ws.clone()),
                provider_id.clone(),
                ProviderType::Claude,
                true,
                &initial_slots,
                false,
            )
            .with_chat_id(chat_a.chat_id.clone()),
            cx,
        );
    });

    visual_cx.run_until_parked();
    let trigger_bounds = visual_cx
        .debug_bounds("composer-context-usage")
        .expect("18px ring trigger must render when usage is present");

    // Updating only composition & session stats while the popover is closed and ring ratio
    // is unchanged must NOT redraw ComposerView or ContextUsagePopover.
    let composer_renders_before = composer.read_with(visual_cx, |c, _| c.render_count());
    let popover_renders_before = popover.read_with(visual_cx, |p, _| p.render_count());

    let enriched_slots = ViewSlots {
        context_composition: Some(ContextComposition {
            segments: vec![
                ContextSegment {
                    label: "System prompt".to_string(),
                    tokens: 25_000,
                    color: None,
                    deferred: false,
                },
                ContextSegment {
                    label: "Messages".to_string(),
                    tokens: 125_000,
                    color: None,
                    deferred: false,
                },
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

    composer.update(visual_cx, |composer, cx| {
        composer.sync_session(
            ComposerSessionState::from_slots(
                Some(ws.clone()),
                provider_id.clone(),
                ProviderType::Claude,
                true,
                &enriched_slots,
                false,
            )
            .with_chat_id(chat_a.chat_id.clone()),
            cx,
        );
    });

    visual_cx.run_until_parked();

    assert_eq!(
        composer.read_with(visual_cx, |c, _| c.render_count()),
        composer_renders_before,
        "detail-only context updates must not redraw ComposerView"
    );
    assert_eq!(
        popover.read_with(visual_cx, |p, _| p.render_count()),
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

    composer.update(visual_cx, |composer, cx| {
        composer.sync_session(
            ComposerSessionState::from_slots(
                Some(ws.clone()),
                provider_id.clone(),
                ProviderType::Claude,
                true,
                &higher_usage_slots,
                false,
            )
            .with_chat_id(chat_a.chat_id.clone()),
            cx,
        );
    });

    visual_cx.run_until_parked();
    assert!(
        popover.read_with(visual_cx, |p, _| p.render_count()) > popover_renders_before,
        "leaf ring entity must redraw when ratio changes"
    );

    // Opening the popover mounts the detail card with adaptive height showing every section.
    popover.update(visual_cx, |p, cx| {
        p.open_popover_for_test(trigger_bounds, cx);
    });
    visual_cx.run_until_parked();
    let popover_bounds = visual_cx
        .debug_bounds("composer-context-usage-popover")
        .expect("context usage detail popover card must mount when opened");
    let cumulative_bounds = visual_cx
        .debug_bounds("composer-context-usage-section-cumulative")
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
                ContextSegment {
                    label: "System prompt".to_string(),
                    tokens: 25_000,
                    color: None,
                    deferred: false,
                },
                ContextSegment {
                    label: "System tools".to_string(),
                    tokens: 18_000,
                    color: None,
                    deferred: false,
                },
                ContextSegment {
                    label: "MCP tools".to_string(),
                    tokens: 12_000,
                    color: None,
                    deferred: false,
                },
                ContextSegment {
                    label: "Memory files".to_string(),
                    tokens: 8_000,
                    color: None,
                    deferred: false,
                },
                ContextSegment {
                    label: "Custom agents".to_string(),
                    tokens: 6_000,
                    color: None,
                    deferred: false,
                },
                ContextSegment {
                    label: "Messages".to_string(),
                    tokens: 101_000,
                    color: None,
                    deferred: false,
                },
            ],
            used_tokens: 170_000,
            max_tokens: Some(200_000),
            raw_max_tokens: None,
            auto_compact_threshold: None,
        }),
        ..higher_usage_slots.clone()
    };

    composer.update(visual_cx, |composer, cx| {
        composer.sync_session(
            ComposerSessionState::from_slots(
                Some(ws.clone()),
                provider_id.clone(),
                ProviderType::Claude,
                true,
                &expanded_composition_slots,
                false,
            )
            .with_chat_id(chat_a.chat_id.clone()),
            cx,
        );
    });

    visual_cx.run_until_parked();
    let expanded_popover_bounds = visual_cx
        .debug_bounds("composer-context-usage-popover")
        .expect("expanded popover bounds");
    let expanded_cumulative_bounds = visual_cx
        .debug_bounds("composer-context-usage-section-cumulative")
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
    let settled_renders = popover.read_with(visual_cx, |p, _| p.render_count());
    visual_cx.run_until_parked();

    assert_eq!(
        popover.read_with(visual_cx, |p, _| p.render_count()),
        settled_renders,
        "settled open popover must incur zero idle redraws"
    );

    // Shrinking back to header-only usage must collapse popover height tightly around the header.
    let minimal_usage_slots = ViewSlots {
        phase: ChatPhase::Ready,
        usage: Some(ContextUsage::new(40_000, 200_000)),
        ..ViewSlots::default()
    };

    composer.update(visual_cx, |composer, cx| {
        composer.sync_session(
            ComposerSessionState::from_slots(
                Some(ws.clone()),
                provider_id.clone(),
                ProviderType::Claude,
                true,
                &minimal_usage_slots,
                false,
            )
            .with_chat_id(chat_a.chat_id.clone()),
            cx,
        );
    });

    visual_cx.run_until_parked();
    let minimal_popover_bounds = visual_cx
        .debug_bounds("composer-context-usage-popover")
        .expect("minimal popover bounds");

    assert!(
        f32::from(minimal_popover_bounds.size.height) < 120.0,
        "header-only popover must shrink tightly to its content height, got {}",
        f32::from(minimal_popover_bounds.size.height)
    );

    // Switching chats immediately closes the popover.
    composer.update(visual_cx, |composer, cx| {
        composer.sync_session(
            ComposerSessionState::from_slots(
                Some(ws.clone()),
                provider_id.clone(),
                ProviderType::Claude,
                true,
                &ViewSlots::default(),
                false,
            )
            .with_chat_id(ChatId::from("chat-b")),
            cx,
        );
    });

    visual_cx.run_until_parked();
    assert!(
        !popover.read_with(visual_cx, |p, _| p.is_popover_open()),
        "switching chats must close the context usage popover"
    );
}

#[gpui::test]
async fn chat_single_click_restores_composer_focus_across_states(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");
    init_test_app(cx);
    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);
    wait_for_runtime(&bridge, visual_cx).await;
    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let chat = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/nmd-click-focus-matrix".to_string(),
                Some("ClickMatrix".to_string()),
                cx,
            )
            .expect("add workspace");

        store
            .create_chat(Some(ws.id), None, Some("Click Matrix".to_string()), cx)
            .expect("create chat")
    });

    visual_cx.run_until_parked();
    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });
    let composer_handle = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_focus_handle(cx)
    });
    let root_handle = view.read_with(visual_cx, |v, cx| v.focus_handle(cx));

    let chat_view = view
        .read_with(visual_cx, |v, cx| {
            v.workspace_view().read(cx).active_chat_view()
        })
        .expect("active chat view");

    // Empty chat: MouseDown must not steal focus to MainView, and clicking while FindBar is open
    // must still return focus to composer.
    let viewport = visual_cx.update(|w, _| w.viewport_size());
    let empty_chat_pos = point(viewport.width * 0.65, viewport.height * 0.35);
    assert!(visual_cx.update(|w, _| composer_handle.is_focused(w)));
    visual_cx.simulate_mouse_down(empty_chat_pos, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();
    assert!(
        visual_cx.update(|w, _| composer_handle.is_focused(w)),
        "MouseDown on empty chat must not steal focus from composer"
    );
    visual_cx.simulate_mouse_up(empty_chat_pos, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();
    assert!(visual_cx.update(|w, _| composer_handle.is_focused(w)));

    // Populate with a user message and assistant message containing a fenced code block.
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
                        id: TranscriptItemId::from("cm-u1"),
                        turn: 1,
                        text: "Hello world".to_string(),
                        attachments: Vec::new(),
                        references: None,
                        created_at_ms: 1_750_000_000_000,
                    })),
                    TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
                        id: TranscriptItemId::from("cm-a1"),
                        turn: 1,
                        text: "Plain reply paragraph.\n\n```rust\nfn main() {}\n```".to_string(),
                        images: None,
                        async_questions: None,
                        streaming: false,
                        created_at_ms: 1_750_000_001_000,
                    })),
                ],
                slots: ViewSlots {
                    phase: ChatPhase::Ready,
                    title: "Click Matrix".to_string(),
                    ..ViewSlots::default()
                },
            },
            cx,
        );
    });

    visual_cx.run_until_parked();
    let reply_bounds = chat_view
        .read_with(visual_cx, |pane, _| pane.segment_bounds(1, 0))
        .expect("reply bounds");

    // Case 1: Focus on root, plain single click on text WITH frame render between mouse down & up.
    visual_cx.update(|window, cx| window.focus(&root_handle, cx));
    visual_cx.run_until_parked();
    assert!(!visual_cx.update(|w, _| composer_handle.is_focused(w)));
    visual_cx.simulate_mouse_down(reply_bounds.center(), MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();
    visual_cx.simulate_mouse_up(reply_bounds.center(), MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();
    assert!(
        visual_cx.update(|w, _| composer_handle.is_focused(w)),
        "Case 1: single click on message text with frame between down/up must focus composer"
    );

    // Case 2: Single click on empty space while composer is ALREADY focused must not bounce focus
    // onto ChatView or bust Topbar/Sidebar/StatusBar PaneSlot caches.
    let empty_pos = point(viewport.width * 0.85, viewport.height * 0.20);
    visual_cx.simulate_mouse_move(empty_pos, None, Modifiers::none());
    visual_cx.run_until_parked();

    let (topbar_before, sidebar_before, status_before) = view.read_with(visual_cx, |v, cx| {
        (
            v.topbar_render_count(cx),
            v.sidebar_render_count(cx),
            v.workspace_view()
                .read(cx)
                .status_bar()
                .read(cx)
                .render_count(),
        )
    });

    visual_cx.simulate_mouse_down(empty_pos, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();
    assert!(
        visual_cx.update(|w, _| composer_handle.is_focused(w)),
        "Case 2: MouseDown in chat must not steal focus from composer"
    );
    visual_cx.simulate_mouse_up(empty_pos, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();
    assert!(visual_cx.update(|w, _| composer_handle.is_focused(w)));

    let (topbar_after, sidebar_after, status_after) = view.read_with(visual_cx, |v, cx| {
        (
            v.topbar_render_count(cx),
            v.sidebar_render_count(cx),
            v.workspace_view()
                .read(cx)
                .status_bar()
                .read(cx)
                .render_count(),
        )
    });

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
    visual_cx.simulate_mouse_down(empty_pos, MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();

    visual_cx.simulate_mouse_up(
        point(px(10.0), px(10.0)),
        MouseButton::Left,
        Modifiers::none(),
    );

    visual_cx.run_until_parked();
    assert!(
        !visual_cx.update(|w, cx| chat_view.read(cx).focus_handle(cx).is_focused(w)),
        "Case 3: MouseDown inside chat + MouseUp outside must not trap focus on ChatView"
    );
    assert!(
        visual_cx.update(|w, _| composer_handle.is_focused(w)),
        "Case 3: composer focus must remain intact when mouse-down in chat is released outside"
    );

    // Case 4: Clicking code block copy button restores focus to composer even when focus was away.
    visual_cx.update(|window, cx| window.focus(&root_handle, cx));
    visual_cx.run_until_parked();
    assert!(!visual_cx.update(|w, _| composer_handle.is_focused(w)));
    let copy_bounds = visual_cx
        .debug_bounds("assistant-cm-a1-code-1-copy")
        .expect("code block copy button bounds");
    visual_cx.simulate_click(copy_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();
    assert!(
        visual_cx.update(|w, _| composer_handle.is_focused(w)),
        "Case 4: clicking code block copy button must return focus to composer"
    );

    // Case 5: Single click in chat while FindBar is open must return focus to composer and accept
    // typing, while clicking inside FindBar must not bounce focus back to composer.
    let mod_prefix = visual_cx.update(|_w, cx| {
        if cx.platform_info().os == OperatingSystem::Mac {
            "cmd"
        } else {
            "ctrl"
        }
    });

    visual_cx.simulate_keystrokes(&format!("{mod_prefix}-f"));
    visual_cx.run_until_parked();
    assert!(chat_view.read_with(visual_cx, |p, _| p.is_find_open()));
    assert!(!visual_cx.update(|w, _| composer_handle.is_focused(w)));

    let chat_viewport_sel: &'static str =
        Box::leak(format!("chat-view:{}", chat.chat_id.as_str()).into_boxed_str());
    let find_bar_sel: &'static str =
        Box::leak(format!("chat-find-bar:{}", chat.chat_id.as_str()).into_boxed_str());
    let chat_viewport = visual_cx
        .debug_bounds(chat_viewport_sel)
        .expect("non-empty chat viewport bounds");
    let find_bounds = visual_cx
        .debug_bounds(find_bar_sel)
        .expect("non-empty chat FindBar bounds");

    assert!(
        find_bounds.top() >= chat_viewport.top()
            && find_bounds.bottom() <= chat_viewport.bottom()
            && find_bounds.left() >= chat_viewport.left()
            && find_bounds.right() <= chat_viewport.right(),
        "Case 5: FindBar ({find_bounds:?}) must be visible inside non-empty ChatView ({chat_viewport:?})"
    );

    visual_cx.simulate_click(find_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();
    assert!(
        !visual_cx.update(|w, _| composer_handle.is_focused(w)),
        "Case 5: clicking inside FindBar must not bounce focus back to composer"
    );

    visual_cx.simulate_click(reply_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();
    assert!(
        visual_cx.update(|w, _| composer_handle.is_focused(w)),
        "Case 5: single clicking chat while FindBar is open must return focus to composer"
    );
    assert!(
        chat_view.read_with(visual_cx, |p, _| p.is_find_open()),
        "Case 5: single clicking chat should keep FindBar open while returning focus to composer"
    );
    visual_cx.simulate_keystrokes("x");
    visual_cx.run_until_parked();

    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "x",
        "Case 5: keystrokes after clicking chat with FindBar open must enter composer"
    );

    // Case 6: Clicking blank composer gutter/card area outside TextAreaView focuses composer
    // instead of bouncing focus to MainView.
    let send_bounds = visual_cx
        .debug_bounds("composer-send-btn")
        .expect("composer-send-btn bounds");
    visual_cx.update(|window, cx| window.focus(&root_handle, cx));
    visual_cx.run_until_parked();

    assert!(!visual_cx.update(|w, _| composer_handle.is_focused(w)));
    let composer_gutter = point(send_bounds.right() + px(14.0), send_bounds.center().y);
    visual_cx.simulate_click(composer_gutter, Modifiers::none());
    visual_cx.run_until_parked();
    assert!(
        visual_cx.update(|w, _| composer_handle.is_focused(w)),
        "Case 6: clicking composer padding/gutter must focus composer input"
    );

    // Case 7: Drag-selecting text and releasing outside ChatView still keeps ChatView focused.
    let drag_start = point(reply_bounds.left() + px(2.0), reply_bounds.center().y);
    let drag_end = point(reply_bounds.right() - px(2.0), reply_bounds.center().y);
    visual_cx.simulate_mouse_down(drag_start, MouseButton::Left, Modifiers::none());
    visual_cx.simulate_mouse_move(drag_end, Some(MouseButton::Left), Modifiers::none());

    visual_cx.simulate_mouse_up(
        point(px(10.0), px(10.0)),
        MouseButton::Left,
        Modifiers::none(),
    );

    visual_cx.run_until_parked();
    assert!(
        visual_cx.update(|w, cx| chat_view.read(cx).focus_handle(cx).is_focused(w)),
        "Case 7: completing a text drag-selection outside ChatView bounds must keep ChatView focused"
    );
}

#[gpui::test]
async fn switching_to_chat_tab_always_focuses_composer_across_entries(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");
    init_test_app(cx);
    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);
    wait_for_runtime(&bridge, visual_cx).await;
    let store = view.read_with(visual_cx, |v, _| v.state().clone());
    let overlays = view.read_with(visual_cx, |v, _| v.overlays().clone());

    let (ws, chat_a, chat_b) = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/nmd-tab-focus".to_string(),
                Some("TabFocus".to_string()),
                cx,
            )
            .expect("add workspace");

        let a = store
            .create_chat(Some(ws.id.clone()), None, Some("Chat A".to_string()), cx)
            .expect("create chat A");
        let b = store
            .create_chat(Some(ws.id.clone()), None, Some("Chat B".to_string()), cx)
            .expect("create chat B");

        (ws, a, b)
    });

    visual_cx.run_until_parked();
    let composer_handle = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_focus_handle(cx)
    });
    let root_handle = view.read_with(visual_cx, |v, cx| v.focus_handle(cx));

    // Open FindBar on Chat B so we verify switching back to a tab with FindBar open still focuses
    // composer instead of stranding focus.
    let mod_prefix = visual_cx.update(|_w, cx| {
        if cx.platform_info().os == OperatingSystem::Mac {
            "cmd"
        } else {
            "ctrl"
        }
    });

    visual_cx.simulate_keystrokes(&format!("{mod_prefix}-f"));
    visual_cx.run_until_parked();
    assert!(!visual_cx.update(|w, _| composer_handle.is_focused(w)));

    // 1. Clicking Chat A row in Sidebar switches tabs and focuses composer.
    let chat_a_selector: &'static str =
        Box::leak(format!("chat-row:{}", chat_a.chat_id.as_str()).into_boxed_str());
    let chat_a_bounds = visual_cx
        .debug_bounds(chat_a_selector)
        .expect("chat A sidebar row");
    visual_cx.simulate_click(chat_a_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();
    assert!(
        visual_cx.update(|w, _| composer_handle.is_focused(w)),
        "clicking a chat tab in sidebar must focus composer"
    );

    // 2. Clicking Chat B (which still has FindBar open) in Sidebar focuses composer.
    let chat_b_selector: &'static str =
        Box::leak(format!("chat-row:{}", chat_b.chat_id.as_str()).into_boxed_str());
    let chat_b_bounds = visual_cx
        .debug_bounds(chat_b_selector)
        .expect("chat B sidebar row");
    visual_cx.simulate_click(chat_b_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();
    assert!(
        visual_cx.update(|w, _| composer_handle.is_focused(w)),
        "switching to a chat tab with FindBar open must focus composer"
    );

    // 3. Clicking the already-active chat tab in Sidebar restores composer focus when focus was
    //    away, and preserves sibling caches when composer is already focused.
    visual_cx.update(|w, cx| w.focus(&root_handle, cx));
    visual_cx.run_until_parked();
    assert!(!visual_cx.update(|w, _| composer_handle.is_focused(w)));
    visual_cx.simulate_click(chat_b_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();
    assert!(
        visual_cx.update(|w, _| composer_handle.is_focused(w)),
        "re-clicking the active chat tab in sidebar must focus composer"
    );

    let (topbar_before, status_before) = view.read_with(visual_cx, |v, cx| {
        (
            v.topbar_render_count(cx),
            v.workspace_view()
                .read(cx)
                .status_bar()
                .read(cx)
                .render_count(),
        )
    });

    visual_cx.simulate_click(chat_b_bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();

    let (topbar_after, status_after) = view.read_with(visual_cx, |v, cx| {
        (
            v.topbar_render_count(cx),
            v.workspace_view()
                .read(cx)
                .status_bar()
                .read(cx)
                .render_count(),
        )
    });

    assert_eq!(
        topbar_after, topbar_before,
        "re-clicking active chat tab when composer is already focused must keep TopbarView cached"
    );
    assert_eq!(
        status_after, status_before,
        "re-clicking active chat tab when composer is already focused must keep StatusBar cached"
    );

    // 4. Switching to Feed and returning to the same Chat B tab must focus composer.
    store.update(visual_cx, |store, cx| {
        store.set_surface(ActiveSurface::Feed, cx);
    });
    visual_cx.run_until_parked();

    visual_cx.update(|w, cx| w.focus(&root_handle, cx));
    visual_cx.run_until_parked();
    assert!(!visual_cx.update(|w, _| composer_handle.is_focused(w)));
    store.update(visual_cx, |store, cx| {
        store.select_chat(&chat_b.chat_id, cx);
    });
    visual_cx.run_until_parked();
    assert!(
        visual_cx.update(|w, _| composer_handle.is_focused(w)),
        "returning from Feed to the active chat tab must focus composer"
    );

    // 5. Switching from a terminal tab back to a chat tab must focus composer.
    let term = store.update(visual_cx, |store, cx| {
        store
            .create_terminal_tab(Some(ws.id.clone()), None, None, cx)
            .expect("create workspace terminal")
    });

    visual_cx.run_until_parked();

    visual_cx.update(|w, cx| w.focus(&root_handle, cx));
    visual_cx.run_until_parked();
    assert!(!visual_cx.update(|w, _| composer_handle.is_focused(w)));
    store.update(visual_cx, |store, cx| {
        store.select_chat(&chat_a.chat_id, cx);
    });
    visual_cx.run_until_parked();
    let _ = term;
    assert!(
        visual_cx.update(|w, _| composer_handle.is_focused(w)),
        "switching from a terminal tab to a chat tab must focus composer"
    );

    // 6. Selecting a chat tab while dismissing a modal (e.g. QuickSearch) must focus composer
    //    instead of stranding focus on MainView.
    overlays.update(visual_cx, |o, cx| o.open_quick_search(cx));
    visual_cx.run_until_parked();
    assert!(!visual_cx.update(|w, _| composer_handle.is_focused(w)));
    store.update(visual_cx, |store, cx| {
        store.select_chat(&chat_b.chat_id, cx);
    });
    overlays.update(visual_cx, |o, cx| o.dismiss_dialogs(cx));
    visual_cx.run_until_parked();
    assert!(
        visual_cx.update(|w, _| composer_handle.is_focused(w)),
        "closing QuickSearch after selecting a chat tab must focus composer"
    );

    // 7. Cmd/Ctrl+2 targets the already-active Chat B tab (index 1 after newest Terminal tab)
    //    and restores composer focus when focus was away; Ctrl+Tab switches to Chat A and focuses
    //    composer too.
    visual_cx.update(|w, cx| w.focus(&root_handle, cx));
    visual_cx.run_until_parked();
    assert!(!visual_cx.update(|w, _| composer_handle.is_focused(w)));

    visual_cx.simulate_keystrokes(&format!("{mod_prefix}-2"));
    visual_cx.run_until_parked();
    assert_eq!(
        store.read_with(visual_cx, |s, _| s.active_chat_id().cloned()),
        Some(chat_b.chat_id.clone())
    );
    assert!(
        visual_cx.update(|w, _| composer_handle.is_focused(w)),
        "SelectTab shortcut targeting an active chat tab must focus composer"
    );

    visual_cx.update(|w, cx| w.focus(&root_handle, cx));
    visual_cx.run_until_parked();
    assert!(!visual_cx.update(|w, _| composer_handle.is_focused(w)));

    visual_cx.simulate_keystrokes("ctrl-tab");
    visual_cx.run_until_parked();
    assert_eq!(
        store.read_with(visual_cx, |s, _| s.active_chat_id().cloned()),
        Some(chat_a.chat_id.clone())
    );
    assert!(
        visual_cx.update(|w, _| composer_handle.is_focused(w)),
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
    let temp_dir = TempDir::new().expect("temp data dir");
    let ws_dir = TempDir::new().expect("workspace dir");

    let (release_tx, release_rx) = oneshot::channel::<()>();
    let release_signal = Arc::new(Mutex::new(Some(release_rx)));
    let signal_for_factory = Arc::clone(&release_signal);

    struct HoldTurnClient {
        events_tx: mpsc::UnboundedSender<ClientEvent>,
        release_signal: Arc<Mutex<Option<oneshot::Receiver<()>>>>,
    }

    impl TestAgentClient for HoldTurnClient {
        fn send_prompt(
            &self,
            _external_chat_id: ExternalChatId,
            submission: PromptSubmission,
        ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>> {
            let tx = self.events_tx.clone();
            let signal = Arc::clone(&self.release_signal);

            Box::pin(async move {
                if submission.text == "hold_turn" {
                    let _ = tx.send(ClientEvent::AssistantTextDelta {
                        delta: "holding...".to_string(),
                    });
                    let rx = signal.lock().take();

                    if let Some(rx) = rx {
                        let _ = rx.await;
                    }
                } else {
                    let _ = tx.send(ClientEvent::AssistantTextDelta {
                        delta: format!("done:{}", submission.text),
                    });
                }

                Ok(PromptOutcome {
                    stop_reason: PromptStopReason::EndTurn,
                    usage: None,
                })
            })
        }
    }

    let factory = simple_client_factory(move |events_tx| HoldTurnClient {
        events_tx,
        release_signal: Arc::clone(&signal_for_factory),
    });
    let bridge = AppRuntime::open_in_memory_with_factory(temp_dir.path(), Some(factory))
        .expect("open in-memory bridge");
    init_test_app(cx);
    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);
    wait_for_runtime(&bridge, visual_cx).await;
    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let chat = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                ws_dir.path().to_string_lossy().to_string(),
                Some("QueueDraft".to_string()),
                cx,
            )
            .expect("add workspace");

        store
            .create_chat(Some(ws.id), None, Some("QueueChat".to_string()), cx)
            .expect("create chat")
    });

    visual_cx.run_until_parked();
    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    // Start a blocking turn and queue a follow-up item.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("hold_turn", window, cx);
        composer.submit_current(window, cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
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

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("queued item", window, cx);
        composer.submit_current(window, cx);
    });
    assert!(
        pump_until(visual_cx, |vcx| vcx.debug_bounds("queued-edit:0").is_some()).await,
        "queued item edit button must appear"
    );

    // Type a real unsent draft, then enter queued-prompt edit mode and modify the queued text.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("real unsent draft", window, cx);
    });
    visual_cx.run_until_parked();
    click_debug_no_park(visual_cx, "queued-edit:0");

    assert!(
        pump_until(visual_cx, |vcx| {
            vcx.debug_bounds("queued-editing-banner").is_some()
        })
        .await,
        "composer must enter queued-prompt edit mode"
    );

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("editing queued text", window, cx);
    });

    // Flushing while editing a queued prompt must preserve the stashed real draft, not the queued text.
    view.update(visual_cx, |main_view, cx| {
        main_view.flush_pending_drafts(cx);
    });
    bridge.flush_db().await;
    let chat_id_check = chat.chat_id.clone();

    let saved = bridge
        .db_for_test()
        .read(move |db| db.get_draft(&chat_id_check))
        .await
        .expect("read draft during queued edit")
        .expect("stashed draft must be persisted");
    assert_eq!(saved.text, "real unsent draft");

    // Cancel queued edit, finish turn, submit the real draft, and confirm SQLite draft is cleared.
    click_debug(visual_cx, "queued-editing-cancel");
    let _ = release_tx.send(());

    assert!(
        pump_until(visual_cx, |vcx| {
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

    composer.update_in(visual_cx, |composer, window, cx| {
        composer.submit_current(window, cx);
    });
    visual_cx.run_until_parked();
    bridge.flush_db().await;
    let chat_id_after = chat.chat_id.clone();

    assert!(
        bridge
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
    init_test_app(cx);
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open bridge");
    let ws_id = WorkspaceId::from("ws-prompt-history");
    let chat_a_id = ChatId::from("chat-prompt-history-a");
    let chat_b_id = ChatId::from("chat-prompt-history-b");

    // Seed workspace, two persisted chats, and Chat A's transcript in SQLite before mounting.
    {
        let db = bridge.db_for_test();
        let root_path = temp_dir.path().to_string_lossy().to_string();
        let ws_id = ws_id.clone();
        let chat_a_id = chat_a_id.clone();
        let chat_b_id = chat_b_id.clone();

        db.write(move |db| {
            db.upsert_workspace(
                &WorkspaceConfig {
                    id: ws_id.clone(),
                    name: "HistoryWS".to_string(),
                    root_path: root_path.clone(),
                    additional_dirs: Vec::new(),
                    trust_policy: None,
                    default_provider_id: None,
                    workspace_type: WorkspaceType::Standard,
                    bot_id: None,
                    temporary: false,
                    pinned: false,
                    created_at_ms: 1_000,
                    updated_at_ms: 1_000,
                },
                None,
            )?;

            let make_record = |chat_id: ChatId, title: &str, tab_order: i64| ChatRecord {
                chat_id: chat_id.clone(),
                workspace_id: ws_id.clone(),
                provider_id: None,
                provider_type: ProviderType::Claude,
                external_chat_id: ExternalChatId::from(format!("ext-{}", chat_id.as_str())),
                cwd: root_path.clone(),
                title: title.to_string(),
                custom_title: None,
                lifecycle: ChatLifecycle::Open,
                hibernated: false,
                pinned: false,
                chat_type: ChatType::Main,
                parent_chat_id: None,
                forked_from_turn: None,
                forked_from_item_id: None,
                pending_handoff_text: None,
                tab_order,
                last_mode_id: None,
                last_model_id: None,
                last_thought_level: None,
                usage: None,
                plan: Vec::new(),
                backend_meta: Default::default(),
                created_at_ms: 1_000,
                updated_at_ms: 2_000,
                last_activity_at_ms: Some(2_000),
                archived_at_ms: None,
            };
            db.upsert_chat(&make_record(chat_a_id.clone(), "Chat A", 0))?;
            db.upsert_chat(&make_record(chat_b_id, "Chat B", 1))?;

            db.append_transcript_items(
                &chat_a_id,
                0,
                &[
                    TranscriptItem::UserMessage(Box::new(UserMessageItem {
                        id: TranscriptItemId::from("hist-u1"),
                        turn: 1,
                        text: "first prompt".to_string(),
                        attachments: Vec::new(),
                        references: None,
                        created_at_ms: 1_000,
                    })),
                    TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
                        id: TranscriptItemId::from("hist-a1"),
                        turn: 1,
                        text: "assistant reply".to_string(),
                        images: None,
                        async_questions: None,
                        streaming: false,
                        created_at_ms: 1_001,
                    })),
                    TranscriptItem::UserMessage(Box::new(UserMessageItem {
                        id: TranscriptItemId::from("hist-u2"),
                        turn: 2,
                        text: "multi line\nsecond line".to_string(),
                        attachments: Vec::new(),
                        references: None,
                        created_at_ms: 2_000,
                    })),
                    TranscriptItem::UserMessage(Box::new(UserMessageItem {
                        id: TranscriptItemId::from("hist-u3"),
                        turn: 3,
                        text: "/review".to_string(),
                        attachments: Vec::new(),
                        references: None,
                        created_at_ms: 3_000,
                    })),
                ],
            )
        })
        .await
        .expect("seed chat A history");
    }

    bridge
        .refresh_initial_hydration_for_test()
        .await
        .expect("refresh hydration");
    let (view, visual_cx) = mount_main_view(bridge, cx);
    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    // Select Chat A so ComposerView hydrates its per-chat history from transcript_items.
    store.update(visual_cx, |store, cx| {
        store.select_chat(&chat_a_id, cx);
    });
    visual_cx.run_until_parked();
    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            composer.read_with(vcx, |c, _| c.prompt_history_len_for_test() == 3)
        })
        .await,
        "Chat A prompt history should hydrate from SQLite transcript_items"
    );

    // Type an unsent draft and persist it before browsing history.
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("unsent draft", window, cx);
        window.focus(&composer.input_focus_handle(cx), cx);
    });
    visual_cx.run_until_parked();

    // 1. First Up recalls "/review" without popping open slash completion.
    visual_cx.simulate_keystrokes("up");
    visual_cx.run_until_parked();
    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "/review"
    );
    assert_eq!(
        composer.read_with(visual_cx, |c, _| c.completion_item_count()),
        0,
        "recalling a slash prompt from history must not open completion popup"
    );

    // 2. Second Up recalls multiline prompt (cursor placed at start -> next Up skips immediately).
    visual_cx.simulate_keystrokes("up");
    visual_cx.run_until_parked();
    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "multi line\nsecond line"
    );

    // 3. Third Up immediately steps to "first prompt" in a single tap.
    visual_cx.simulate_keystrokes("up");
    visual_cx.run_until_parked();
    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "first prompt"
    );

    // 4. Down steps forward back through history and finally restores the stashed draft.
    visual_cx.simulate_keystrokes("down");
    visual_cx.run_until_parked();
    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "multi line\nsecond line"
    );

    visual_cx.simulate_keystrokes("down");
    visual_cx.run_until_parked();
    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "/review"
    );
    visual_cx.simulate_keystrokes("down");
    visual_cx.run_until_parked();
    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "unsent draft"
    );

    // 5. Switching tabs while browsing history unmodified must preserve Chat A's real draft
    //    and keep Chat B's history isolated.
    visual_cx.simulate_keystrokes("up");
    visual_cx.run_until_parked();
    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "/review"
    );
    store.update(visual_cx, |store, cx| {
        store.select_chat(&chat_b_id, cx);
    });
    visual_cx.run_until_parked();

    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "",
        "Chat B starts empty"
    );

    composer.update_in(visual_cx, |composer, window, cx| {
        window.focus(&composer.input_focus_handle(cx), cx);
    });
    visual_cx.run_until_parked();
    visual_cx.simulate_keystrokes("up");
    visual_cx.run_until_parked();

    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "",
        "Chat B has no history of its own and must not leak Chat A history"
    );

    // Optimistic in-memory recording works immediately in Chat B with zero DB writes.
    composer.update(visual_cx, |composer, cx| {
        composer.record_submitted_prompt(Some(&chat_b_id), "chat B fresh prompt", cx);
    });
    visual_cx.simulate_keystrokes("up");
    visual_cx.run_until_parked();
    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "chat B fresh prompt"
    );

    // Returning to Chat A restores the real unsent draft (not "/review").
    store.update(visual_cx, |store, cx| {
        store.select_chat(&chat_a_id, cx);
    });
    visual_cx.run_until_parked();

    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "unsent draft"
    );
    assert_eq!(
        store.read_with(visual_cx, |s, _| {
            s.draft_for_chat(&chat_a_id).map(|d| d.text.clone())
        }),
        Some("unsent draft".to_string())
    );

    // 6. Editing a recalled history entry detaches from browsing mode so Down does not overwrite it.
    composer.update_in(visual_cx, |composer, window, cx| {
        window.focus(&composer.input_focus_handle(cx), cx);
    });
    visual_cx.run_until_parked();
    visual_cx.simulate_keystrokes("up");
    visual_cx.run_until_parked();
    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "/review"
    );

    visual_cx.simulate_keystrokes("space");
    visual_cx.run_until_parked();
    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "/review "
    );
    visual_cx.simulate_keystrokes("down");
    visual_cx.run_until_parked();

    assert_eq!(
        composer.read_with(visual_cx, |c, cx| c.draft_text(cx)),
        "/review ",
        "editing a recalled entry must detach from history browsing"
    );
}
