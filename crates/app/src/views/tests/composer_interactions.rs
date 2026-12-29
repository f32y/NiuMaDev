use std::fs;
use std::sync::Arc;

use gpui::TestAppContext;
use nmd_base::id::ProviderId;
use nmd_chat::agent_client::{PromptOutcome, PromptStopReason};
use nmd_chat::test_support::{ScriptedAgentClient, TurnScript, fn_client_factory};
use nmd_protocol::chat::{
    ChatConfigOption, ChatPatch, ChatPhase, ConfigSelectOption, FileReference, FileReferenceType,
    SlashCommand, ViewOp, ViewSlotPatch, ViewSlots,
};
use nmd_protocol::fixtures::select_config_option;
use nmd_protocol::provider::ProviderType;
use nmd_storage::provider::ProviderApiConfig;
use parking_lot::Mutex;
use tempfile::TempDir;

use super::super::test_support::{AppTestHarness, pump_until, wait_until};
use super::helpers::{TINY_PNG, mock_capture_factory};
use crate::app_runtime::AppRuntime;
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
