use std::collections::BTreeMap;
use std::fs;
use std::time::Duration;

use gpui::{
    Focusable, Keystroke, Modifiers, MouseButton, OperatingSystem, ScrollDelta, ScrollEvent,
    ScrollSource, TestAppContext, TextRenderingMode, TouchPhase, VisualTestContext, point, px,
};
use nmd_base::FieldPatch;
use nmd_base::id::{
    ChatId, ExternalChatId, McpServerId, ProviderId, TerminalProfileId, ThemeId, TranscriptItemId,
    WorkspaceId,
};
use nmd_chat::workspace::{McpImportConflictStrategy, parse_mcp_config_json};
use nmd_protocol::chat::ChatBackendMeta;
use nmd_protocol::provider::{DiscoveredProviderModel, ProviderType};
use nmd_protocol::state::ChatWidthPreference;
use nmd_protocol::terminal::{TerminalProfile, TerminalProfileIcon, TerminalProfileSource};
use nmd_protocol::trust::WorkspaceTrustPolicy;
use nmd_protocol::workspace::{ChatLifecycle, ChatType, WorkspaceType};
use nmd_storage::Database;
use nmd_storage::mcp::{
    McpManagedLaunch, McpServerConfig, McpServerScope, McpSharedIdleShutdown, McpTransportConfig,
};
use nmd_storage::preferences::{
    AppPreferencesPatch, DEFAULT_STATUS_BAR_ITEMS, FontAntialiasing, StatusBarItemConfig,
    StatusBarItemId, ThemePreference,
};
use nmd_storage::provider::{ProviderApiConfig, ProviderOptions};
use nmd_storage::records::{ChatRecord, WorkspaceConfig};
use nmd_storage::theme::DiffPalettePreference;
use nmd_ui::{ActiveTheme, OverlayMotion, set_system_font_catalog};
use tempfile::TempDir;

use super::super::test_support::{click_debug, init_test_app, mount_main_view, pump_until};
use crate::app_runtime::{AppRuntime, now_ms};
use crate::app_state::ActiveSurface;
use crate::shortcuts::{
    ACTION_CHAT_NEW, ACTION_NAV_QUICK_SEARCH, ActiveShortcuts, find_shortcut_conflicts,
    keystroke_to_shortcut_spec,
};
use crate::views::settings_dialog::SettingsSection;

#[gpui::test]
async fn settings_dialog_opens_as_modal_and_persists_preferences(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("open bridge");
    init_test_app(cx);
    let (view, visual_cx) = mount_main_view(bridge, cx);

    let (store, overlays, settings_dialog) = view.read_with(visual_cx, |main_view, _| {
        (
            main_view.state().clone(),
            main_view.overlays().clone(),
            main_view.settings_dialog().clone(),
        )
    });

    overlays.update(visual_cx, |overlays, cx| {
        overlays.open_settings(cx);
    });
    visual_cx.run_until_parked();

    // Opening Settings as a modal must not replace the workspace surface or pollute nav history.
    assert_eq!(
        view.read_with(visual_cx, |main_view, cx| main_view.active_surface(cx)),
        ActiveSurface::Workspace
    );
    assert!(!store.read_with(visual_cx, |store, _| store.can_go_back()));

    let modal_bounds = visual_cx
        .debug_bounds("modal-card:settings-modal")
        .expect("settings modal card should render");

    assert!(
        f32::from(modal_bounds.size.width) >= 740.0,
        "settings modal should render at full two-column width, got {modal_bounds:?}"
    );
    assert!(
        f32::from(modal_bounds.size.height) >= 520.0,
        "settings modal should render at full modal height, got {modal_bounds:?}"
    );
    assert!(
        visual_cx
            .debug_bounds("settings-codex-merge-skills")
            .is_some(),
        "Codex slash skill merge toggle should render under General"
    );

    settings_dialog.update(visual_cx, |dialog, cx| {
        dialog.set_section_for_test(SettingsSection::Appearance, cx);
    });
    visual_cx.run_until_parked();
    let accent_row_bounds = visual_cx
        .debug_bounds("settings-accent-row")
        .expect("accent row should render in Appearance");
    let accent_select_bounds = visual_cx
        .debug_bounds("settings-accent-select")
        .expect("accent color dropdown should render in Appearance");

    assert!(
        f32::from(accent_row_bounds.size.height) <= 96.0,
        "accent row must stay compact without vertical label collapse, got {accent_row_bounds:?}"
    );
    assert!(
        accent_select_bounds.origin.x >= modal_bounds.origin.x
            && accent_select_bounds.origin.x + accent_select_bounds.size.width
                <= modal_bounds.origin.x + modal_bounds.size.width,
        "accent dropdown must fit inside modal card width: select={accent_select_bounds:?}, modal={modal_bounds:?}"
    );

    let select_y_before = f32::from(accent_select_bounds.origin.y);

    store.update(visual_cx, |store, cx| {
        store.update_prefs(
            |p| p.accent_color = FieldPatch::Set("#8B5CF6".to_string()),
            cx,
        );
    });

    visual_cx.run_until_parked();

    let select_y_after = f32::from(
        visual_cx
            .debug_bounds("settings-accent-select")
            .expect("accent dropdown after custom accent")
            .origin
            .y,
    );

    assert!(
        (select_y_after - select_y_before).abs() < 0.01,
        "selecting an accent color must not shift dropdown vertically: before={select_y_before}, after={select_y_after}"
    );

    assert!(
        !store.read_with(visual_cx, |s, _| {
            s.preferences().monitor_external_session_changes
        }),
        "external session change monitoring must default to off"
    );

    store.update(visual_cx, |store, cx| {
        store.patch_preferences(
            AppPreferencesPatch {
                auto_pre_trust_workspaces: Some(false),
                merge_provider_skills_in_slash: Some(true),
                monitor_external_session_changes: Some(true),
                notify_on_turn_complete: Some(true),
                notify_on_approval: Some(false),
                reduce_motion: Some(true),
                ..AppPreferencesPatch::default()
            },
            cx,
        );
    });

    overlays.update(visual_cx, |overlays, cx| {
        overlays.dismiss_dialogs(cx);
    });
    visual_cx.run_until_parked();
    assert!(!overlays.read_with(visual_cx, |overlays, _| overlays.is_settings_open()));
    assert!(!overlays.read_with(visual_cx, |overlays, _| overlays.is_settings_mounted()));
    view.read_with(visual_cx, |mv, cx| mv.state().read(cx).runtime().clone())
        .flush_db()
        .await;

    let reopened = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("reopen bridge");
    let hydrated = reopened.hydrate_initial_state().expect("rehydrate");
    let prefs = hydrated.persisted_app_state.preferences;
    assert!(!prefs.auto_pre_trust_workspaces);
    assert!(prefs.merge_provider_skills_in_slash);
    assert!(prefs.monitor_external_session_changes);
    assert!(prefs.notify_on_turn_complete);
    assert!(!prefs.notify_on_approval);
    assert!(prefs.reduce_motion);
}

#[gpui::test]
async fn settings_dialog_preserves_zoom_when_leaving_non_appearance_pages(cx: &mut TestAppContext) {
    init_test_app(cx);
    let dir = TempDir::new().expect("temp dir");
    let runtime = AppRuntime::open_in_memory(dir.path()).expect("in-memory runtime");
    let (view, visual_cx) = mount_main_view(runtime, cx);

    let (store, overlays, dialog) = view.read_with(visual_cx, |v, _| {
        (
            v.state().clone(),
            v.overlays().clone(),
            v.settings_dialog().clone(),
        )
    });

    let zoom = store.update(visual_cx, |store, cx| {
        assert!(store.step_font_sizes(1.0, cx));
        (
            store.preferences().font_size,
            store.preferences().transcript_font_size,
        )
    });

    overlays.update(visual_cx, |o, cx| o.open_settings(cx));
    visual_cx.run_until_parked();
    dialog.update(visual_cx, |d, cx| {
        d.set_section_for_test(SettingsSection::Shortcuts, cx)
    });
    overlays.update(visual_cx, |o, cx| o.dismiss_dialogs(cx));
    visual_cx.run_until_parked();
    store.read_with(visual_cx, |store, _| {
        let prefs = store.preferences();
        assert_eq!((prefs.font_size, prefs.transcript_font_size), zoom);
    });
}

#[gpui::test]
async fn settings_dialog_exit_transition_respects_reduce_motion(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");
    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge, cx);
    let (store, overlays) = view.read_with(visual_cx, |main_view, _| {
        (main_view.state().clone(), main_view.overlays().clone())
    });
    overlays.update(visual_cx, |overlays, cx| {
        overlays.open_settings(cx);
    });
    visual_cx.run_until_parked();
    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(32));

    let enter_frames = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();
    assert!(
        enter_frames > 0,
        "opening SettingsDialog should animate entrance frames"
    );

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(450));
    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();
    overlays.update(visual_cx, |overlays, cx| {
        overlays.dismiss_dialogs(cx);
    });
    visual_cx.run_until_parked();

    assert!(!overlays.read_with(visual_cx, |overlays, _| overlays.is_settings_open()));
    assert!(
        overlays.read_with(visual_cx, |overlays, _| overlays.is_settings_mounted()),
        "SettingsDialog should remain mounted during shrink-fade exit"
    );

    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(32));
    let exit_frames = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();
    assert!(
        exit_frames > 0,
        "dismissing SettingsDialog should animate exit frames"
    );

    visual_cx
        .background_executor
        .advance_clock(OverlayMotion::DIALOG_EXIT_DURATION + Duration::from_millis(50));
    let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    visual_cx.run_until_parked();

    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0,
        "unmounted SettingsDialog must not leave pending animation frames"
    );

    assert!(
        !overlays.read_with(visual_cx, |overlays, _| overlays.is_settings_mounted()),
        "SettingsDialog must unmount after exit duration"
    );
    assert!(
        visual_cx
            .debug_bounds("modal-card:settings-modal")
            .is_none()
    );

    store.update(visual_cx, |store, cx| {
        store.patch_preferences(
            AppPreferencesPatch {
                reduce_motion: Some(true),
                ..AppPreferencesPatch::default()
            },
            cx,
        );
    });

    overlays.update(visual_cx, |overlays, cx| {
        overlays.open_settings(cx);
    });
    visual_cx.run_until_parked();

    assert_eq!(
        visual_cx.update(|window, cx| window.simulate_next_frame(cx)),
        0,
        "reduce_motion must skip SettingsDialog enter frames"
    );

    overlays.update(visual_cx, |overlays, cx| {
        overlays.dismiss_dialogs(cx);
    });
    visual_cx.run_until_parked();
    assert!(
        !overlays.read_with(visual_cx, |overlays, _| overlays.is_settings_mounted()),
        "reduce_motion must unmount SettingsDialog immediately on dismiss"
    );
}

#[gpui::test]
async fn settings_agent_providers_navigation_and_master_detail_render(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open bridge");
    init_test_app(cx);
    let (view, visual_cx) = mount_main_view(bridge, cx);

    let (overlays, settings_dialog) = view.read_with(visual_cx, |main_view, _| {
        (
            main_view.overlays().clone(),
            main_view.settings_dialog().clone(),
        )
    });

    overlays.update(visual_cx, |overlays, cx| {
        overlays.open_settings(cx);
    });
    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds("settings-nav-group:Agent").is_some(),
        "Settings sidebar must render the Agent group header"
    );
    assert!(
        visual_cx
            .debug_bounds("settings-nav-item:Providers")
            .is_some(),
        "Settings sidebar must render the Providers sub-item under Agent"
    );

    settings_dialog.update(visual_cx, |dialog, cx| {
        dialog.set_section_for_test(SettingsSection::Providers, cx);
    });
    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds("settings-providers-panel").is_some(),
        "Providers section must render full-bleed master-detail panel"
    );
    assert!(
        visual_cx
            .debug_bounds("provider-rail-row:antigravity")
            .is_some()
    );
    assert!(visual_cx.debug_bounds("provider-rail-row:claude").is_some());
    assert!(visual_cx.debug_bounds("provider-rail-row:codex").is_some());
    assert!(visual_cx.debug_bounds("provider-rail-row:dsh").is_some());
    assert!(visual_cx.debug_bounds("provider-rail-global-env").is_some());

    // Select Claude Code (two-word name) and verify the detail title stays strictly single-line.
    let panel = settings_dialog.update(visual_cx, |dlg, cx| dlg.providers_panel_for_test(cx));
    panel.update(visual_cx, |panel, cx| {
        panel.select_provider_for_test(ProviderId::from("claude"), cx);
    });
    visual_cx.run_until_parked();
    let title_bounds = visual_cx
        .debug_bounds("provider-detail-title")
        .expect("provider detail title must render");

    assert!(
        title_bounds.size.height <= px(28.0),
        "provider detail title must stay on a single line, got {:?}",
        title_bounds.size.height
    );

    // Seed discovered models and verify merged single-row default selectors, compact row height,
    // and editing a model's display name and ID via the edit modal.
    let store = view.read_with(visual_cx, |main_view, _| main_view.state().clone());

    store.update(visual_cx, |s, cx| {
        s.set_provider_discovered_models(
            ProviderId::from("claude"),
            vec![
                DiscoveredProviderModel {
                    slug: "claude-sonnet-4".to_string(),
                    name: "Claude Sonnet 4".to_string(),
                    description: Some("Balanced model".to_string()),
                    is_default: Some(true),
                    options: None,
                },
                DiscoveredProviderModel {
                    slug: "claude-opus-4".to_string(),
                    name: "Claude Opus 4".to_string(),
                    description: Some("Deep reasoning".to_string()),
                    is_default: None,
                    options: None,
                },
            ],
            cx,
        );
    });

    visual_cx.run_until_parked();
    let model_sel_bounds = visual_cx
        .debug_bounds("provider-default-model")
        .expect("default model select");
    let effort_sel_bounds = visual_cx
        .debug_bounds("provider-default-effort")
        .expect("default effort select");
    assert!(
        (model_sel_bounds.center().y - effort_sel_bounds.center().y).abs() <= px(4.0),
        "default model and default effort selectors must be on the same horizontal row"
    );

    let sonnet_initial = visual_cx
        .debug_bounds("provider-model-row:claude-sonnet-4")
        .expect("sonnet model row");
    let opus_initial = visual_cx
        .debug_bounds("provider-model-row:claude-opus-4")
        .expect("opus model row");

    assert!(
        sonnet_initial.size.height <= px(30.0),
        "compact model row must be <= 30px tall, got {:?}",
        sonnet_initial.size.height
    );
    assert!(sonnet_initial.center().y < opus_initial.center().y);

    // Scroll the detail pane so the model list rows sit inside the visible scroll viewport
    // before simulating drag-and-drop and click interactions.
    let scroll_shift = (sonnet_initial.origin.y - px(260.0)).max(px(0.0));
    panel.update(visual_cx, |panel, cx| {
        panel.scroll_detail_to_offset_for_test(-scroll_shift, cx);
    });
    visual_cx.run_until_parked();
    let sonnet_row = visual_cx
        .debug_bounds("provider-model-row:claude-sonnet-4")
        .expect("visible sonnet model row");
    let opus_row = visual_cx
        .debug_bounds("provider-model-row:claude-opus-4")
        .expect("visible opus model row");

    // Verify the Hide button sits to the right of the Edit button (last button on the row).
    let sonnet_edit_btn = visual_cx
        .debug_bounds("model-edit-claude-sonnet-4")
        .expect("sonnet edit button");
    let sonnet_hide_btn = visual_cx
        .debug_bounds("model-hide-claude-sonnet-4")
        .expect("sonnet hide button");
    assert!(
        sonnet_hide_btn.origin.x > sonnet_edit_btn.origin.x,
        "hide button must be placed after the edit button"
    );

    // Drag claude-sonnet-4 down onto claude-opus-4 to reorder.
    visual_cx.simulate_mouse_down(sonnet_row.center(), MouseButton::Left, Modifiers::none());

    visual_cx.simulate_mouse_move(
        point(sonnet_row.center().x, sonnet_row.center().y + px(12.0)),
        Some(MouseButton::Left),
        Modifiers::none(),
    );

    visual_cx.simulate_mouse_move(
        opus_row.center(),
        Some(MouseButton::Left),
        Modifiers::none(),
    );

    visual_cx.simulate_mouse_up(opus_row.center(), MouseButton::Left, Modifiers::none());
    visual_cx.run_until_parked();
    let sonnet_after = visual_cx
        .debug_bounds("provider-model-row:claude-sonnet-4")
        .expect("sonnet row after drag");
    let opus_after = visual_cx
        .debug_bounds("provider-model-row:claude-opus-4")
        .expect("opus row after drag");
    assert!(
        opus_after.center().y < sonnet_after.center().y,
        "dragging claude-sonnet-4 onto claude-opus-4 must move claude-opus-4 above"
    );

    // Click Hide on claude-opus-4 and confirm it stays in-place (above claude-sonnet-4)
    // instead of jumping into a separate Hidden section below.
    click_debug(visual_cx, "model-hide-claude-opus-4");
    let opus_hidden_bounds = visual_cx
        .debug_bounds("provider-model-row:claude-opus-4")
        .expect("hidden opus row stays rendered");
    let sonnet_after_hide = visual_cx
        .debug_bounds("provider-model-row:claude-sonnet-4")
        .expect("sonnet row after hiding opus");
    assert!(
        opus_hidden_bounds.center().y < sonnet_after_hide.center().y,
        "hiding claude-opus-4 must keep it in-place instead of moving it to a separate Hidden section"
    );

    // Verify Save, Revert, and Allow-bypass controls have been removed.
    assert!(
        visual_cx.debug_bounds("provider-save-btn").is_none(),
        "Save button must be removed"
    );
    assert!(
        visual_cx.debug_bounds("provider-revert-btn").is_none(),
        "Revert button must be removed"
    );
    assert!(
        visual_cx.debug_bounds("provider-allow-bypass").is_none(),
        "Allow bypass toggle must be removed"
    );
    assert!(
        visual_cx
            .debug_bounds("provider-default-permission")
            .is_some(),
        "Default permission selector must render in Providers settings"
    );

    panel.update(visual_cx, |panel, cx| {
        panel.edit_model_via_modal_for_test(
            "claude-sonnet-4",
            "Sonnet Custom",
            "claude-sonnet-custom",
            cx,
        );
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            store.read_with(vcx, |s, _| {
                s.provider_by_id(&ProviderId::from("claude"))
                    .and_then(|p| p.models.as_ref())
                    .is_some_and(|m| {
                        m.custom_models
                            .iter()
                            .any(|entry| entry.slug == "claude-sonnet-custom")
                    })
            })
        })
        .await,
        "custom model edit should persist to store"
    );

    let claude_models = store.read_with(visual_cx, |s, _| {
        s.provider_by_id(&ProviderId::from("claude"))
            .and_then(|p| p.models.clone())
            .expect("claude model settings persisted immediately")
    });

    assert!(claude_models.custom_models.iter().any(|entry| {
        entry.slug == "claude-sonnet-custom" && entry.name.as_deref() == Some("Sonnet Custom")
    }));
    assert!(
        claude_models
            .hidden_models
            .iter()
            .any(|slug| slug == "claude-opus-4"),
        "clicking the Hide button must persist claude-opus-4 in hidden_models"
    );
    assert!(
        claude_models
            .hidden_models
            .iter()
            .any(|slug| slug == "claude-sonnet-4")
    );
    assert_eq!(
        claude_models
            .model_order
            .iter()
            .position(|slug| slug == "claude-opus-4"),
        Some(0),
        "drag-and-drop reorder must persist claude-opus-4 at index 0"
    );
}

#[gpui::test]
async fn settings_providers_wizard_secrets_global_env_and_restart_persistence(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("open bridge");
    init_test_app(cx);
    let (view, visual_cx) = mount_main_view(bridge, cx);

    let (overlays, settings_dialog) = view.read_with(visual_cx, |main_view, _| {
        (
            main_view.overlays().clone(),
            main_view.settings_dialog().clone(),
        )
    });

    overlays.update(visual_cx, |overlays, cx| {
        overlays.open_settings(cx);
    });
    let panel = settings_dialog.update(visual_cx, |dlg, cx| {
        dlg.set_section_for_test(SettingsSection::Providers, cx);
        dlg.providers_panel_for_test(cx)
    });
    visual_cx.run_until_parked();

    // 1. Create a custom ACP provider via wizard.
    panel.update(visual_cx, |panel, cx| {
        panel.create_acp_provider_for_test("gemini-cli", "My Gemini", cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            view.read_with(vcx, |main_view, cx| {
                main_view
                    .state()
                    .read(cx)
                    .providers()
                    .iter()
                    .any(|p| p.name == "My Gemini")
            })
        })
        .await,
        "custom ACP provider must be persisted"
    );

    let created_id = view.read_with(visual_cx, |main_view, cx| {
        main_view
            .state()
            .read(cx)
            .providers()
            .iter()
            .find(|p| p.name == "My Gemini")
            .map(|p| p.id.clone())
    });
    let created_id = created_id.expect("custom ACP provider must be persisted");

    // 2. Import .env variables (discrete modal action) and verify immediate persistence + redaction.
    panel.update(visual_cx, |panel, cx| {
        panel.select_provider_for_test(created_id.clone(), cx);
        panel.import_dotenv_for_test(
            "export GEMINI_API_KEY=\"sk-gem-secret\"\nHTTP_PROXY=http://127.0.0.1:7890",
            cx,
        );
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            view.read_with(vcx, |main_view, cx| {
                main_view
                    .state()
                    .read(cx)
                    .provider_by_id(&created_id)
                    .is_some_and(|p| p.env.iter().any(|entry| entry.name == "GEMINI_API_KEY"))
            })
        })
        .await,
        "imported dotenv vars must persist"
    );

    // Verify client-side state receives redacted secret immediately without manual Save.
    let saved_provider = view.read_with(visual_cx, |main_view, cx| {
        main_view
            .state()
            .read(cx)
            .provider_by_id(&created_id)
            .cloned()
            .expect("provider present")
    });

    let api_key_var = saved_provider
        .env
        .iter()
        .find(|entry| entry.name == "GEMINI_API_KEY")
        .expect("GEMINI_API_KEY saved immediately");
    assert!(api_key_var.sensitive);
    assert_eq!(api_key_var.redacted, Some(true));
    assert!(api_key_var.value.is_empty());

    // 3. Edit a text input (command) and verify it stays deferred until switching provider,
    //    then auto-saves on provider switch while preserving existing encrypted ciphertext.
    visual_cx.update(|window, cx| {
        panel.update(cx, |panel, cx| {
            panel.set_binary_path_input_for_test("gemini-custom-cmd", window, cx);
        });
    });

    visual_cx.run_until_parked();

    let before_switch_cmd = view.read_with(visual_cx, |main_view, cx| {
        match &main_view
            .state()
            .read(cx)
            .provider_by_id(&created_id)
            .expect("provider present")
            .options
        {
            ProviderOptions::Acp(opts) => opts.command.clone(),
            _ => String::new(),
        }
    });

    assert_ne!(
        before_switch_cmd, "gemini-custom-cmd",
        "text input edits must stay deferred while typing"
    );
    panel.update(visual_cx, |panel, cx| {
        panel.select_provider_for_test(ProviderId::from("claude"), cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            view.read_with(vcx, |main_view, cx| {
                matches!(
                    main_view
                        .state()
                        .read(cx)
                        .provider_by_id(&created_id)
                        .map(|p| &p.options),
                    Some(ProviderOptions::Acp(opts)) if opts.command == "gemini-custom-cmd"
                )
            })
        })
        .await,
        "switching to another provider must auto-save pending text edits"
    );

    let after_switch_cmd = view.read_with(visual_cx, |main_view, cx| {
        match &main_view
            .state()
            .read(cx)
            .provider_by_id(&created_id)
            .expect("provider present")
            .options
        {
            ProviderOptions::Acp(opts) => opts.command.clone(),
            _ => String::new(),
        }
    });

    assert_eq!(
        after_switch_cmd, "gemini-custom-cmd",
        "switching to another provider must auto-save pending text edits"
    );

    // 4. Edit Display Name on Claude and verify switching Settings section auto-saves it.
    visual_cx.update(|window, cx| {
        panel.update(cx, |panel, cx| {
            panel.set_display_name_input_for_test("Claude Renamed", window, cx);
        });
    });

    visual_cx.run_until_parked();
    settings_dialog.update(visual_cx, |dlg, cx| {
        dlg.set_section_for_test(SettingsSection::General, cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            view.read_with(vcx, |main_view, cx| {
                main_view
                    .state()
                    .read(cx)
                    .provider_by_id(&ProviderId::from("claude"))
                    .is_some_and(|p| p.name == "Claude Renamed")
            })
        })
        .await,
        "switching Settings section must auto-save pending text edits"
    );

    let claude_name_after_section = view.read_with(visual_cx, |main_view, cx| {
        main_view
            .state()
            .read(cx)
            .provider_by_id(&ProviderId::from("claude"))
            .expect("claude present")
            .name
            .clone()
    });

    assert_eq!(
        claude_name_after_section, "Claude Renamed",
        "switching Settings section must auto-save pending text edits"
    );

    // 5. Return to Providers, edit Claude executable path, and verify closing Settings auto-saves it.
    settings_dialog.update(visual_cx, |dlg, cx| {
        dlg.set_section_for_test(SettingsSection::Providers, cx);
    });

    visual_cx.update(|window, cx| {
        panel.update(cx, |panel, cx| {
            panel.set_binary_path_input_for_test("/opt/bin/claude-custom", window, cx);
        });
    });

    visual_cx.run_until_parked();
    overlays.update(visual_cx, |overlays, cx| {
        overlays.dismiss_dialogs(cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            view.read_with(vcx, |main_view, cx| {
                matches!(
                    main_view
                        .state()
                        .read(cx)
                        .provider_by_id(&ProviderId::from("claude"))
                        .map(|p| &p.options),
                    Some(ProviderOptions::Claude(opts)) if opts.binary_path == "/opt/bin/claude-custom"
                )
            })
        })
        .await,
        "closing Settings dialog must auto-save pending text edits"
    );

    let claude_bin_after_close = view.read_with(visual_cx, |main_view, cx| {
        match &main_view
            .state()
            .read(cx)
            .provider_by_id(&ProviderId::from("claude"))
            .expect("claude present")
            .options
        {
            ProviderOptions::Claude(opts) => opts.binary_path.clone(),
            _ => String::new(),
        }
    });

    assert_eq!(
        claude_bin_after_close, "/opt/bin/claude-custom",
        "closing Settings dialog must auto-save pending text edits"
    );

    // 6. Reopen Settings, switch to Global Environment, import .env (immediate discrete save),
    //    edit a Global Env text value (deferred), then close the window to verify window-close flush.
    overlays.update(visual_cx, |overlays, cx| {
        overlays.open_settings(cx);
    });
    panel.update(visual_cx, |panel, cx| {
        panel.select_global_env_for_test(cx);
        panel.import_dotenv_for_test("SHARED_API_TOKEN=global-tok-99\nNO_PROXY=localhost", cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            view.read_with(vcx, |main_view, cx| {
                main_view
                    .state()
                    .read(cx)
                    .global_env()
                    .iter()
                    .any(|entry| entry.name == "NO_PROXY" && entry.value == "localhost")
            })
        })
        .await,
        "global env dotenv import must persist"
    );

    visual_cx.update(|window, cx| {
        panel.update(cx, |panel, cx| {
            panel.set_global_env_row_value_for_test("NO_PROXY", "localhost,127.0.0.1", window, cx);
        });
    });

    visual_cx.run_until_parked();

    let no_proxy_before_close = view.read_with(visual_cx, |main_view, cx| {
        main_view
            .state()
            .read(cx)
            .global_env()
            .iter()
            .find(|entry| entry.name == "NO_PROXY")
            .map(|entry| entry.value.clone())
    });

    assert_eq!(
        no_proxy_before_close.as_deref(),
        Some("localhost"),
        "global env text edit must stay deferred while typing"
    );

    // Closing the window triggers on_window_closed (and releases panel entities) to flush pending edits.
    visual_cx.update(|window, _| {
        window.remove_window();
    });
    drop(panel);
    let bridge_for_flush =
        view.read_with(visual_cx, |mv, cx| mv.state().read(cx).runtime().clone());
    drop(settings_dialog);
    drop(overlays);
    drop(view);
    cx.run_until_parked();

    bridge_for_flush.flush_db().await;

    // 7. Reopen SQLite + secret.key from disk and verify everything survived & decrypts.
    let reopened = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("reopen bridge");
    let hydrated = reopened.hydrate_initial_state().expect("rehydrate");

    let persisted_gemini = hydrated
        .providers
        .iter()
        .find(|p| p.id == created_id)
        .expect("custom provider survived restart");
    assert_eq!(persisted_gemini.name, "My Gemini");
    assert_eq!(persisted_gemini.ty(), ProviderType::Acp);

    let persisted_key = persisted_gemini
        .env
        .iter()
        .find(|entry| entry.name == "GEMINI_API_KEY")
        .expect("secret metadata survived");
    assert_eq!(persisted_key.redacted, Some(true));
    assert!(persisted_key.value.is_empty());

    let persisted_claude = hydrated
        .providers
        .iter()
        .find(|p| p.id == ProviderId::from("claude"))
        .expect("claude survived restart");
    assert_eq!(persisted_claude.name, "Claude Renamed");

    let persisted_global_token = hydrated
        .global_env
        .iter()
        .find(|entry| entry.name == "SHARED_API_TOKEN")
        .expect("global secret survived");
    assert_eq!(persisted_global_token.redacted, Some(true));
    assert!(persisted_global_token.value.is_empty());

    let persisted_no_proxy = hydrated
        .global_env
        .iter()
        .find(|entry| entry.name == "NO_PROXY")
        .expect("global NO_PROXY survived window close");

    assert_eq!(
        persisted_no_proxy.value, "localhost,127.0.0.1",
        "closing window must flush pending Global Env text edit"
    );
}

#[gpui::test]
async fn settings_providers_enable_guard_default_reassignment_reset_and_delete(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open bridge");
    init_test_app(cx);
    let (view, visual_cx) = mount_main_view(bridge, cx);

    let store = view.read_with(visual_cx, |main_view, _| main_view.state().clone());

    // Disabling the current default provider automatically reassigns default_provider_id.
    let initial_default = store.read_with(visual_cx, |s, _| s.default_provider_id().clone());
    let disable_task = store.update(visual_cx, |s, cx| {
        s.set_provider_enabled(&initial_default, false, cx)
    });
    disable_task
        .await
        .expect("disable default when others are enabled");
    let reassigned = store.read_with(visual_cx, |s, _| s.default_provider_id().clone());
    assert_ne!(reassigned, initial_default);

    // Disable two more built-ins so only one remains enabled.
    let all_ids: Vec<ProviderId> = store.read_with(visual_cx, |s, _| {
        s.providers().iter().map(|p| p.id.clone()).collect()
    });
    let mut enabled_remaining: Vec<ProviderId> = all_ids
        .into_iter()
        .filter(|id| id != &initial_default)
        .collect();
    let last_enabled = enabled_remaining.pop().expect("at least one remaining");

    for id in enabled_remaining {
        let disable_task = store.update(visual_cx, |s, cx| s.set_provider_enabled(&id, false, cx));
        disable_task.await.expect("disable secondary provider");
    }

    // Disabling the final enabled provider must be rejected.
    let disable_last_err = store
        .update(visual_cx, |s, cx| {
            s.set_provider_enabled(&last_enabled, false, cx)
        })
        .await;

    assert!(
        disable_last_err.is_err(),
        "must not disable the last enabled provider"
    );

    // Built-in providers cannot be deleted, but can be reset to defaults.
    let delete_builtin_err = store.update(visual_cx, |s, cx| {
        s.delete_provider(&ProviderId::from("claude"), cx)
    });
    assert!(delete_builtin_err.is_err());

    let mut modified_claude = store.read_with(visual_cx, |s, _| {
        s.provider_by_id(&ProviderId::from("claude"))
            .cloned()
            .expect("claude")
    });
    modified_claude.name = "Custom Claude".to_string();
    modified_claude.enabled = true;
    store
        .update(visual_cx, |s, cx| s.save_provider(modified_claude, cx))
        .await
        .expect("save modified");

    let restored = store.update(visual_cx, |s, cx| {
        s.reset_builtin_provider(&ProviderId::from("claude"), cx)
            .expect("reset built-in")
    });
    assert_eq!(restored.name, "Claude Code");
    assert!(restored.enabled);
}

#[gpui::test]
async fn settings_appearance_custom_themes_typography_and_status_bar_roundtrip(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");
    init_test_app(cx);
    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);

    let (store, overlays, settings_dialog) = view.read_with(visual_cx, |v, _| {
        (
            v.state().clone(),
            v.overlays().clone(),
            v.settings_dialog().clone(),
        )
    });
    overlays.update(visual_cx, |o, cx| o.open_settings(cx));
    settings_dialog.update(visual_cx, |d, cx| {
        d.set_section_for_test(SettingsSection::Appearance, cx);
    });
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("settings-light-theme-select")
            .is_some(),
        "Appearance section should render independent light theme selector"
    );
    assert!(
        visual_cx
            .debug_bounds("settings-dark-theme-select")
            .is_some(),
        "Appearance section should render independent dark theme selector"
    );
    assert!(
        visual_cx
            .debug_bounds("settings-code-theme-select")
            .is_some(),
        "Appearance section should render code syntax theme selector"
    );
    assert!(
        visual_cx.debug_bounds("settings-accent-select").is_some(),
        "Appearance section should render color-dot accent dropdown"
    );
    assert!(
        visual_cx
            .debug_bounds("settings-diff-palette-select")
            .is_some(),
        "Appearance section should render diff palette selector"
    );
    assert!(
        visual_cx
            .debug_bounds("settings-font-family-select")
            .is_some(),
        "Appearance section should render searchable font family selector"
    );

    let dec_bounds_before = visual_cx
        .debug_bounds("settings-font-size-dec")
        .expect("Appearance section should render font size decrement button");
    let input_bounds_before = visual_cx
        .debug_bounds("settings-font-size-input")
        .expect("Appearance section should render manual font size input");
    let inc_bounds_before = visual_cx
        .debug_bounds("settings-font-size-inc")
        .expect("Appearance section should render font size increment button");

    assert!(
        visual_cx.debug_bounds("settings-font-size-reset").is_none(),
        "Reset button should be hidden at default font size"
    );

    // Verify manual font size typing, live apply, clamping on Enter, arrow stepping, and invalid revert.
    let appearance_panel =
        settings_dialog.update(visual_cx, |dialog, cx| dialog.appearance_panel_for_test(cx));
    let font_size_input = appearance_panel.read_with(visual_cx, |panel, _| {
        panel.font_size_input_for_test().clone()
    });

    font_size_input.update_in(visual_cx, |input, window, cx| {
        input.clear(window, cx);
        let handle = input.focus_handle(cx);
        window.focus(&handle, cx);
    });

    visual_cx.simulate_input("20.5");
    visual_cx.run_until_parked();
    visual_cx.update(|_window, cx| {
        assert!((cx.theme().typography.body_font_size - 20.5).abs() < 0.01);
    });

    let reset_bounds = visual_cx
        .debug_bounds("settings-font-size-reset")
        .expect("Reset button should appear when font size differs from default");
    let dec_bounds_after = visual_cx
        .debug_bounds("settings-font-size-dec")
        .expect("Font size decrement button should remain rendered");
    let input_bounds_after = visual_cx
        .debug_bounds("settings-font-size-input")
        .expect("Font size input should remain rendered");
    let inc_bounds_after = visual_cx
        .debug_bounds("settings-font-size-inc")
        .expect("Font size increment button should remain rendered");

    assert!(
        reset_bounds.right() < dec_bounds_after.left(),
        "Reset button should appear to the left of the minus button (reset={reset_bounds:?}, dec={dec_bounds_after:?})"
    );
    assert!(
        (inc_bounds_after.origin.x - inc_bounds_before.origin.x).abs() < px(0.5)
            && (input_bounds_after.origin.x - input_bounds_before.origin.x).abs() < px(0.5)
            && (dec_bounds_after.origin.x - dec_bounds_before.origin.x).abs() < px(0.5),
        "Showing the reset button should not shift the stepper controls horizontally"
    );

    // Out-of-range value clamps to CHAT_FONT_SIZE_MAX (24) on Enter.
    font_size_input.update_in(visual_cx, |input, window, cx| {
        input.clear(window, cx);
    });
    visual_cx.simulate_input("99");
    visual_cx.simulate_keystrokes("enter");
    visual_cx.run_until_parked();
    visual_cx.update(|_window, cx| {
        assert!((cx.theme().typography.body_font_size - 24.0).abs() < 0.01);
    });

    assert_eq!(
        font_size_input.read_with(visual_cx, |input, _| input.text().to_string()),
        "24"
    );

    // Arrow down steps font size by 0.5 while input is focused.
    visual_cx.simulate_keystrokes("down");
    visual_cx.run_until_parked();
    visual_cx.update(|_window, cx| {
        assert!((cx.theme().typography.body_font_size - 23.5).abs() < 0.01);
    });
    assert_eq!(
        font_size_input.read_with(visual_cx, |input, _| input.text().to_string()),
        "23.5"
    );

    // Non-half decimal snaps to nearest 0.5 on Enter (14.3 -> 14.5).
    font_size_input.update_in(visual_cx, |input, window, cx| {
        input.clear(window, cx);
    });
    visual_cx.simulate_input("14.3");
    visual_cx.simulate_keystrokes("enter");
    visual_cx.run_until_parked();
    assert_eq!(
        font_size_input.read_with(visual_cx, |input, _| input.text().to_string()),
        "14.5"
    );

    // Invalid input reverts to last committed value on Enter; Escape does not close Settings.
    font_size_input.update_in(visual_cx, |input, window, cx| {
        input.clear(window, cx);
    });
    visual_cx.simulate_input("abc");
    visual_cx.simulate_keystrokes("enter");
    visual_cx.run_until_parked();
    assert_eq!(
        font_size_input.read_with(visual_cx, |input, _| input.text().to_string()),
        "14.5"
    );

    font_size_input.update_in(visual_cx, |input, window, cx| {
        input.clear(window, cx);
    });
    visual_cx.simulate_input("5");
    visual_cx.simulate_keystrokes("escape");
    visual_cx.run_until_parked();

    assert_eq!(
        font_size_input.read_with(visual_cx, |input, _| input.text().to_string()),
        "14.5"
    );
    assert!(
        overlays.read_with(visual_cx, |o, _| o.is_settings_open()),
        "Escape from font size input should revert draft without dismissing Settings"
    );

    // Verify independent Chat transcript font size defaults to 14px, supports manual input + arrow stepping, and renders reset on the left.
    let transcript_font_size_input = appearance_panel.read_with(visual_cx, |panel, _| {
        panel.transcript_font_size_input_for_test().clone()
    });

    assert_eq!(
        transcript_font_size_input.read_with(visual_cx, |input, _| input.text().to_string()),
        "14"
    );

    assert!(
        visual_cx
            .debug_bounds("settings-transcript-font-size-reset")
            .is_none(),
        "Transcript font size reset button should be hidden at default 14px"
    );

    transcript_font_size_input.update_in(visual_cx, |input, window, cx| {
        input.clear(window, cx);
        let handle = input.focus_handle(cx);
        window.focus(&handle, cx);
    });

    visual_cx.simulate_input("16.5");
    visual_cx.run_until_parked();
    visual_cx.update(|_window, cx| {
        assert!((cx.theme().typography.compact_font_size - 16.5).abs() < 0.01);
    });

    let transcript_reset_bounds = visual_cx
        .debug_bounds("settings-transcript-font-size-reset")
        .expect("Transcript reset button should appear when size differs from default");
    let transcript_dec_bounds = visual_cx
        .debug_bounds("settings-transcript-font-size-dec")
        .expect("Transcript decrement button should remain rendered");
    assert!(
        transcript_reset_bounds.right() < transcript_dec_bounds.left(),
        "Transcript reset button should appear to the left of the minus button"
    );

    visual_cx.simulate_keystrokes("up");
    visual_cx.run_until_parked();
    visual_cx.update(|_window, cx| {
        assert!((cx.theme().typography.compact_font_size - 17.0).abs() < 0.01);
    });
    assert_eq!(
        transcript_font_size_input.read_with(visual_cx, |input, _| input.text().to_string()),
        "17"
    );

    // Seed system fonts and verify FontSelect search, Enter commit, and Escape dismissal without closing Settings.
    visual_cx.update(|_window, cx| {
        set_system_font_catalog(
            vec![
                ".AppleSystemUIFont".to_string(),
                "Segoe UI Variable Text".to_string(),
                "Inter".to_string(),
                "Cascadia Mono".to_string(),
                "JetBrains Mono".to_string(),
                "PingFang SC".to_string(),
                "Georgia".to_string(),
                "Menlo".to_string(),
            ],
            cx,
        );
    });

    let appearance_panel =
        settings_dialog.update(visual_cx, |dialog, cx| dialog.appearance_panel_for_test(cx));

    let (ui_font_select, mono_font_select, font_select) =
        appearance_panel.read_with(visual_cx, |panel, _| {
            (
                panel.ui_font_select_for_test().clone(),
                panel.mono_font_select_for_test().clone(),
                panel.font_select_for_test().clone(),
            )
        });

    // Pick a custom UI font and monospace font through the new FontSelect controls.
    ui_font_select.update_in(visual_cx, |picker, window, cx| {
        picker.open(window, cx);
        picker.set_search_query_for_test("inter", cx);
    });
    visual_cx.run_until_parked();
    visual_cx.simulate_keystrokes("enter");
    visual_cx.run_until_parked();
    visual_cx.update(|_window, cx| {
        assert_eq!(cx.theme().ui_font_family.as_ref(), "Inter");
    });

    mono_font_select.update_in(visual_cx, |picker, window, cx| {
        picker.open(window, cx);
        picker.set_search_query_for_test("cascadia", cx);
    });

    visual_cx.run_until_parked();
    visual_cx.simulate_keystrokes("enter");
    visual_cx.run_until_parked();
    visual_cx.update(|_window, cx| {
        assert_eq!(cx.theme().mono_font_family.as_ref(), "Cascadia Mono");
    });
    font_select.update_in(visual_cx, |picker, window, cx| {
        picker.open(window, cx);
    });
    visual_cx.run_until_parked();

    assert!(
        font_select.read_with(visual_cx, |picker, _| picker.is_open()),
        "Font selector should open without blocking"
    );

    // Pressing Escape closes the font popover while keeping the Settings modal open.
    visual_cx.simulate_keystrokes("escape");
    visual_cx.run_until_parked();
    assert!(
        !font_select.read_with(visual_cx, |picker, _| picker.is_open()),
        "Escape should close the open font selector"
    );
    assert!(
        overlays.read_with(visual_cx, |o, _| o.is_settings_open()),
        "Escape from font selector should not dismiss the Settings modal"
    );

    // Reopen, search for JetBrains Mono, and commit with Enter.
    font_select.update_in(visual_cx, |picker, window, cx| {
        picker.open(window, cx);
        picker.set_search_query_for_test("jet", cx);
    });
    visual_cx.run_until_parked();

    visual_cx.simulate_keystrokes("enter");
    visual_cx.run_until_parked();

    visual_cx.update(|_window, cx| {
        assert_eq!(
            cx.theme().prose_font_family.as_deref(),
            Some("JetBrains Mono")
        );
    });

    let custom_json = r##"{
        "version": 1,
        "id": "amber-lab",
        "name": "Amber Lab",
        "variants": {
            "light": {
                "colors": {
                    "bgApp": "#FAF6F0",
                    "bgSidebar": "#F2ECE1",
                    "bgPanel": "#FFFFFF",
                    "fgPrimary": "#1E1915",
                    "accent": "#C26D1F"
                }
            },
            "dark": {
                "colors": {
                    "bgApp": "#181411",
                    "bgSidebar": "#110E0C",
                    "bgPanel": "#211C18",
                    "fgPrimary": "#F5EFE6",
                    "accent": "#E69545"
                }
            }
        }
    }"##;

    let imported = store.update(visual_cx, |store, cx| {
        store
            .import_custom_theme(custom_json, cx)
            .expect("import custom theme")
    });
    assert_eq!(imported.id, ThemeId::from("amber-lab"));

    store.update(visual_cx, |store, cx| {
        store.update_prefs(
            |p| {
                p.theme = Some(ThemePreference::Light);
                p.light_theme_id = Some(ThemeId::from("amber-lab"));
                p.dark_theme_id = Some(ThemeId::from("ocean"));
                p.ui_font_family = FieldPatch::Set("Inter".to_string());
                p.mono_font_family = FieldPatch::Set("Cascadia Mono".to_string());
                p.font_antialiasing = Some(FontAntialiasing::Off);
                p.font_size = Some(18.5);
                p.transcript_font_size = Some(15.5);
                p.chat_font_family = FieldPatch::Set("Georgia".to_string());
                p.code_theme = Some("dracula".to_string());
                p.diff_palette = Some(DiffPalettePreference::ColorblindSafe);
                p.chat_width = Some(ChatWidthPreference::Wide);
            },
            cx,
        );
    });

    visual_cx.run_until_parked();

    visual_cx.update(|_window, cx| {
        let theme = cx.theme();
        assert_eq!(theme.id.as_ref(), "amber-lab");
        assert!((theme.typography.body_font_size - 18.5).abs() < 0.01);
        assert!((theme.typography.compact_font_size - 15.5).abs() < 0.01);
        assert_eq!(theme.ui_font_family.as_ref(), "Inter");
        assert_eq!(theme.mono_font_family.as_ref(), "Cascadia Mono");
        assert_eq!(theme.prose_font_family.as_deref(), Some("Georgia"));
        assert_eq!(theme.code_theme.as_deref(), Some("dracula"));
        assert_eq!(cx.text_rendering_mode(), TextRenderingMode::Aliased);
    });

    store.update(visual_cx, |store, cx| {
        store.update_prefs(
            |p| p.font_antialiasing = Some(FontAntialiasing::Grayscale),
            cx,
        );
    });

    visual_cx.run_until_parked();
    visual_cx.update(|_window, cx| {
        assert_eq!(cx.text_rendering_mode(), TextRenderingMode::Grayscale);
    });

    // Switch to Dark mode and verify independent dark theme ("ocean") activates.
    store.update(visual_cx, |store, cx| {
        store.update_prefs(|p| p.theme = Some(ThemePreference::Dark), cx);
    });
    visual_cx.run_until_parked();
    visual_cx.update(|_window, cx| {
        assert_eq!(cx.theme().id.as_ref(), "ocean");
    });

    // Deleting the selected light custom theme falls back to "default".
    store.update(visual_cx, |store, cx| {
        let deleted = store
            .delete_custom_theme(&ThemeId::from("amber-lab"), cx)
            .expect("delete custom theme");
        assert!(deleted);
    });

    visual_cx.run_until_parked();
    let rehydrated = bridge
        .rehydrate_state_for_test()
        .await
        .expect("rehydrate state");

    assert_eq!(
        rehydrated.persisted_app_state.preferences.light_theme_id,
        ThemeId::from("default")
    );
    assert_eq!(
        rehydrated.persisted_app_state.preferences.dark_theme_id,
        ThemeId::from("ocean")
    );
    assert_eq!(rehydrated.persisted_app_state.preferences.font_size, 18.5);
    assert_eq!(
        rehydrated
            .persisted_app_state
            .preferences
            .ui_font_family
            .as_deref(),
        Some("Inter")
    );
    assert_eq!(
        rehydrated
            .persisted_app_state
            .preferences
            .mono_font_family
            .as_deref(),
        Some("Cascadia Mono")
    );
    assert_eq!(
        rehydrated.persisted_app_state.preferences.font_antialiasing,
        FontAntialiasing::Grayscale
    );
    assert_eq!(
        rehydrated
            .persisted_app_state
            .preferences
            .chat_font_family
            .as_deref(),
        Some("Georgia")
    );
    assert_eq!(
        rehydrated.persisted_app_state.preferences.code_theme,
        "dracula"
    );
    assert_eq!(
        rehydrated.persisted_app_state.preferences.diff_palette,
        DiffPalettePreference::ColorblindSafe
    );
    assert_eq!(
        rehydrated.persisted_app_state.preferences.chat_width,
        ChatWidthPreference::Wide
    );

    // Reorder and reset status bar items.
    store.update(visual_cx, |store, cx| {
        store.update_prefs(
            |p| {
                p.status_bar_items = Some(vec![
                    StatusBarItemConfig {
                        id: StatusBarItemId::TokensPerSec,
                        visible: true,
                    },
                    StatusBarItemConfig {
                        id: StatusBarItemId::GitBranch,
                        visible: false,
                    },
                    StatusBarItemConfig {
                        id: StatusBarItemId::Ttft,
                        visible: true,
                    },
                    StatusBarItemConfig {
                        id: StatusBarItemId::CacheHitRate,
                        visible: true,
                    },
                ]);
            },
            cx,
        );
    });

    assert_eq!(
        store.read_with(visual_cx, |s, _| s.preferences().status_bar_items[0].id),
        StatusBarItemId::TokensPerSec
    );

    store.update(visual_cx, |store, cx| {
        store.update_prefs(
            |p| p.status_bar_items = Some(DEFAULT_STATUS_BAR_ITEMS.to_vec()),
            cx,
        );
    });

    assert_eq!(
        store.read_with(visual_cx, |s, _| s.preferences().status_bar_items[0].id),
        StatusBarItemId::GitBranch
    );
}

#[gpui::test]
async fn settings_status_bar_dual_lane_drag_drop_reorder_and_quick_toggle(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");
    init_test_app(cx);
    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);

    let (store, overlays, settings_dialog, status_bar) = view.read_with(visual_cx, |v, cx| {
        (
            v.state().clone(),
            v.overlays().clone(),
            v.settings_dialog().clone(),
            v.workspace_view().read(cx).status_bar().clone(),
        )
    });
    overlays.update(visual_cx, |o, cx| o.open_settings(cx));
    settings_dialog.update(visual_cx, |d, cx| {
        d.set_section_for_test(SettingsSection::Appearance, cx);
    });

    visual_cx.run_until_parked();
    settings_dialog.update(visual_cx, |d, cx| {
        d.scroll_to_bottom_for_test(cx);
    });
    visual_cx.run_until_parked();

    let available_lane = visual_cx
        .debug_bounds("status-bar-lane:available")
        .expect("available status bar lane");
    let active_lane = visual_cx
        .debug_bounds("status-bar-lane:active")
        .expect("active status bar lane");

    assert!(
        available_lane.size.height >= px(48.0),
        "empty available lane must keep drop target height"
    );
    assert!(
        active_lane.size.height >= px(48.0),
        "active lane must have valid drop target height"
    );
    assert!(
        available_lane.center().y < active_lane.center().y,
        "available lane must render above active lane"
    );

    let simulate_drag = |visual_cx: &mut gpui::VisualTestContext,
                         from: gpui::Point<gpui::Pixels>,
                         to: gpui::Point<gpui::Pixels>| {
        visual_cx.simulate_mouse_down(from, MouseButton::Left, Modifiers::none());

        visual_cx.simulate_mouse_move(
            point(from.x + px(10.0), from.y),
            Some(MouseButton::Left),
            Modifiers::none(),
        );

        visual_cx.simulate_mouse_move(to, Some(MouseButton::Left), Modifiers::none());
        visual_cx.simulate_mouse_up(to, MouseButton::Left, Modifiers::none());
        visual_cx.run_until_parked();
    };

    let active_ids = |visual_cx: &mut gpui::VisualTestContext| -> Vec<StatusBarItemId> {
        store.read_with(visual_cx, |s, _| {
            s.preferences()
                .status_bar_items
                .iter()
                .filter(|item| item.visible)
                .map(|item| item.id)
                .collect()
        })
    };

    let available_ids = |visual_cx: &mut gpui::VisualTestContext| -> Vec<StatusBarItemId> {
        store.read_with(visual_cx, |s, _| {
            s.preferences()
                .status_bar_items
                .iter()
                .filter(|item| !item.visible)
                .map(|item| item.id)
                .collect()
        })
    };

    // 1. Drag TTFT from Active lane into empty Available lane to hide it.
    let ttft_chip = visual_cx
        .debug_bounds("status-bar-chip:ttft")
        .expect("ttft chip in active lane");
    assert!(
        active_lane.contains(&ttft_chip.center()),
        "ttft chip should start inside active lane"
    );

    simulate_drag(
        visual_cx,
        point(ttft_chip.origin.x + px(14.0), ttft_chip.center().y),
        available_lane.center(),
    );

    assert_eq!(available_ids(visual_cx), vec![StatusBarItemId::Ttft]);
    assert_eq!(
        active_ids(visual_cx),
        vec![
            StatusBarItemId::GitBranch,
            StatusBarItemId::CacheHitRate,
            StatusBarItemId::TokensPerSec,
        ]
    );

    let ttft_in_available = visual_cx
        .debug_bounds("status-bar-chip:ttft")
        .expect("ttft chip after moving to available lane");
    let available_lane_after = visual_cx
        .debug_bounds("status-bar-lane:available")
        .expect("available lane after drop");
    assert!(
        available_lane_after.contains(&ttft_in_available.center()),
        "ttft chip must now render inside the available lane"
    );

    // 2. Reorder within Active lane: drag TokensPerSec onto the left half of GitBranch.
    let tps_chip = visual_cx
        .debug_bounds("status-bar-chip:tokens-per-sec")
        .expect("tokens-per-sec chip");
    let git_chip = visual_cx
        .debug_bounds("status-bar-chip:git-branch")
        .expect("git-branch chip");

    simulate_drag(
        visual_cx,
        point(tps_chip.origin.x + px(14.0), tps_chip.center().y),
        point(git_chip.origin.x + px(6.0), git_chip.center().y),
    );

    assert_eq!(
        active_ids(visual_cx),
        vec![
            StatusBarItemId::TokensPerSec,
            StatusBarItemId::GitBranch,
            StatusBarItemId::CacheHitRate,
        ]
    );

    // 3. Reorder forward within Active lane: drag TokensPerSec onto the right half of CacheHitRate.
    let tps_chip = visual_cx
        .debug_bounds("status-bar-chip:tokens-per-sec")
        .expect("tokens-per-sec chip at index 0");
    let cache_chip = visual_cx
        .debug_bounds("status-bar-chip:cache-hit-rate")
        .expect("cache-hit-rate chip at index 2");

    simulate_drag(
        visual_cx,
        point(tps_chip.origin.x + px(14.0), tps_chip.center().y),
        point(cache_chip.right() - px(6.0), cache_chip.center().y),
    );

    assert_eq!(
        active_ids(visual_cx),
        vec![
            StatusBarItemId::GitBranch,
            StatusBarItemId::CacheHitRate,
            StatusBarItemId::TokensPerSec,
        ]
    );

    // 4. Drag TTFT from Available lane back into Active lane right before CacheHitRate.
    let ttft_chip = visual_cx
        .debug_bounds("status-bar-chip:ttft")
        .expect("ttft chip in available lane");
    let cache_chip = visual_cx
        .debug_bounds("status-bar-chip:cache-hit-rate")
        .expect("cache-hit-rate chip in active lane");

    simulate_drag(
        visual_cx,
        point(ttft_chip.origin.x + px(14.0), ttft_chip.center().y),
        point(cache_chip.origin.x + px(6.0), cache_chip.center().y),
    );

    assert!(available_ids(visual_cx).is_empty());
    assert_eq!(
        active_ids(visual_cx),
        vec![
            StatusBarItemId::GitBranch,
            StatusBarItemId::Ttft,
            StatusBarItemId::CacheHitRate,
            StatusBarItemId::TokensPerSec,
        ]
    );

    // Verify live StatusBar reflects the exact active order.
    let live_ids: Vec<StatusBarItemId> = status_bar
        .read_with(visual_cx, |bar, cx| bar.item_displays_for_test(cx))
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    assert_eq!(live_ids, active_ids(visual_cx));

    // 5. Quick-click x removes GitBranch to Available, and clicking + appends it back to Active.
    click_debug(visual_cx, "status-bar-chip-action:git-branch");
    assert_eq!(available_ids(visual_cx), vec![StatusBarItemId::GitBranch]);
    assert_eq!(
        active_ids(visual_cx),
        vec![
            StatusBarItemId::Ttft,
            StatusBarItemId::CacheHitRate,
            StatusBarItemId::TokensPerSec,
        ]
    );

    click_debug(visual_cx, "status-bar-chip-action:git-branch");
    assert!(available_ids(visual_cx).is_empty());
    assert_eq!(
        active_ids(visual_cx),
        vec![
            StatusBarItemId::Ttft,
            StatusBarItemId::CacheHitRate,
            StatusBarItemId::TokensPerSec,
            StatusBarItemId::GitBranch,
        ]
    );
}

#[gpui::test]
async fn settings_workspaces_shortcuts_mcp_and_diagnostics_roundtrip(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let workspace_dir = temp_dir.path().join("settings-ws");
    let extra_dir = temp_dir.path().join("extra-lib");
    fs::create_dir_all(&workspace_dir).expect("create workspace dir");
    fs::create_dir_all(&extra_dir).expect("create extra dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");
    init_test_app(cx);
    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);

    let (store, overlays, settings_dialog) = view.read_with(visual_cx, |v, _| {
        (
            v.state().clone(),
            v.overlays().clone(),
            v.settings_dialog().clone(),
        )
    });

    // 1. Workspaces settings: rename, default provider/model/thought, extra dirs, trust policy.
    let mut ws = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(workspace_dir.display().to_string(), None, cx)
            .expect("add workspace")
    });

    let first_provider_id = store.read_with(visual_cx, |s, _| s.providers()[0].id.clone());
    ws.name = "Renamed Project".to_string();
    ws.default_provider_id = Some(first_provider_id.clone());
    ws.trust_policy = Some(WorkspaceTrustPolicy::AgentAsks);

    ws.additional_dirs = vec![
        extra_dir.display().to_string(),
        extra_dir.display().to_string(),
        workspace_dir.display().to_string(),
    ];

    let updated_ws = store.update(visual_cx, |store, cx| {
        store.update_workspace(ws.clone(), cx).expect("update ws")
    });
    assert_eq!(updated_ws.name, "Renamed Project");
    assert_eq!(
        updated_ws.additional_dirs,
        vec![extra_dir.display().to_string()]
    );
    assert_eq!(
        updated_ws.trust_policy,
        Some(WorkspaceTrustPolicy::AgentAsks)
    );

    let rehydrated_ws = bridge
        .rehydrate_state_for_test()
        .await
        .expect("rehydrate ws")
        .workspaces
        .into_iter()
        .find(|entry| entry.id == ws.id)
        .expect("persisted workspace");
    assert_eq!(rehydrated_ws.name, "Renamed Project");
    assert_eq!(rehydrated_ws.default_provider_id, Some(first_provider_id));

    // Verify Workspaces renders as a full-bleed master-detail split layout and switches cleanly.
    overlays.update(visual_cx, |o, cx| o.open_settings(cx));
    settings_dialog.update(visual_cx, |d, cx| {
        d.set_section_for_test(SettingsSection::Workspaces, cx);
    });
    visual_cx.run_until_parked();
    let ws_rail_selector: &'static str =
        Box::leak(format!("workspace-rail-row:{}", ws.id.as_str()).into_boxed_str());

    assert!(
        visual_cx
            .debug_bounds("settings-workspaces-panel")
            .is_some(),
        "Workspaces section should render full-bleed split panel"
    );
    assert!(
        visual_cx.debug_bounds(ws_rail_selector).is_some(),
        "Workspaces master rail should list the workspace row"
    );
    assert!(
        visual_cx.debug_bounds("workspace-rail-global").is_some(),
        "Workspaces master rail should include Global defaults row"
    );
    assert!(
        visual_cx.debug_bounds("workspace-detail-title").is_some(),
        "Workspaces detail pane should render selected workspace header"
    );
    assert!(
        visual_cx.debug_bounds("settings-ws-provider").is_some(),
        "Workspaces detail pane should render workspace provider selector"
    );

    let workspaces_panel =
        settings_dialog.update(visual_cx, |d, cx| d.workspaces_panel_for_test(cx));
    workspaces_panel.update(visual_cx, |panel, cx| {
        panel.select_global_defaults_for_test(cx);
    });
    visual_cx.run_until_parked();

    assert!(
        visual_cx.debug_bounds("settings-ws-provider").is_none(),
        "Switching to Global defaults should replace workspace detail controls"
    );
    workspaces_panel.update(visual_cx, |panel, cx| {
        panel.select_workspace(ws.id.clone(), cx);
    });
    visual_cx.run_until_parked();
    assert!(
        visual_cx.debug_bounds("settings-ws-provider").is_some(),
        "Switching back to workspace rail row should restore workspace detail controls"
    );

    // 2. Shortcuts section: record a shortcut, detect conflicts, unbind, reset.

    settings_dialog.update(visual_cx, |d, cx| {
        d.set_section_for_test(SettingsSection::Shortcuts, cx);
    });
    visual_cx.run_until_parked();
    settings_dialog.update(visual_cx, |d, cx| {
        d.scroll_to_offset_y_for_test(px(260.0), cx);
    });
    visual_cx.run_until_parked();
    click_debug(visual_cx, "shortcut-record:nav.quickSearch");

    let shortcuts_panel = settings_dialog.update(visual_cx, |d, cx| d.shortcuts_panel_for_test(cx));
    assert_eq!(
        shortcuts_panel.read_with(visual_cx, |p, _| p.recording_action_for_test()),
        Some(ACTION_NAV_QUICK_SEARCH)
    );

    visual_cx.simulate_keystrokes("cmd-shift-p");
    visual_cx.run_until_parked();
    assert_eq!(
        shortcuts_panel.read_with(visual_cx, |p, _| p.recording_action_for_test()),
        None
    );
    let recorded_spec = keystroke_to_shortcut_spec(
        &Keystroke::parse_with_os("cmd-shift-p", OperatingSystem::Mac).expect("keystroke"),
        OperatingSystem::Mac,
    );
    assert_eq!(recorded_spec.as_deref(), Some("secondary-shift-p"));

    visual_cx.update(|_window, cx| {
        let overrides = cx.global::<ActiveShortcuts>().overrides();
        assert!(overrides.contains_key(ACTION_NAV_QUICK_SEARCH));
    });

    // Verify conflict detection when two actions share the same binding.
    store.update(visual_cx, |store, cx| {
        store.set_keybinding(ACTION_NAV_QUICK_SEARCH, Some("secondary-n".to_string()), cx);
    });
    let overrides = store.read_with(visual_cx, |s, _| s.preferences().keybindings.clone());
    let conflicts = find_shortcut_conflicts(&overrides, OperatingSystem::Mac);
    assert!(conflicts.contains_key(ACTION_NAV_QUICK_SEARCH));
    assert!(conflicts.contains_key(ACTION_CHAT_NEW));
    store.update(visual_cx, |store, cx| {
        store.reset_all_keybindings(cx);
    });
    assert!(store.read_with(visual_cx, |s, _| s.preferences().keybindings.is_empty()));

    // 3. Agent -> MCP section: CRUD, JSON import (Skip vs Overwrite), Escape closes inline editor.
    settings_dialog.update(visual_cx, |d, cx| {
        d.set_section_for_test(SettingsSection::Mcp, cx);
    });
    visual_cx.run_until_parked();
    click_debug(visual_cx, "mcp-add-server");
    let mcp_panel = settings_dialog.update(visual_cx, |d, cx| d.mcp_panel_for_test(cx));
    assert!(mcp_panel.read_with(visual_cx, |p, _| p.is_editor_open_for_test()));
    visual_cx.simulate_keystrokes("escape");
    visual_cx.run_until_parked();
    assert!(!mcp_panel.read_with(visual_cx, |p, _| p.is_editor_open_for_test()));
    assert!(overlays.read_with(visual_cx, |o, _| o.is_settings_open()));

    let saved_stdio = store.update(visual_cx, |store, cx| {
        store
            .save_mcp_server(
                McpServerConfig {
                    id: McpServerId::from(String::new()),
                    name: "filesystem".to_string(),
                    scope: McpServerScope::Global,
                    workspace_id: None,
                    enabled: true,
                    updated_at_ms: now_ms(),
                    transport: McpTransportConfig::Stdio {
                        command: "npx".to_string(),
                        args: vec!["-y".to_string(), "mcp-fs".to_string()],
                        env: Vec::new(),
                        share_via_http: false,
                    },
                },
                cx,
            )
            .expect("save stdio mcp server")
    });

    assert_eq!(store.read_with(visual_cx, |s, _| s.mcp_servers().len()), 1);

    let import_json = r#"{
        "mcpServers": {
            "filesystem": { "command": "uvx", "args": ["mcp-fs-v2"] },
            "docs": { "url": "https://mcp.example.com/sse", "transport": "sse" }
        }
    }"#;
    let parsed_skip = parse_mcp_config_json(import_json, McpServerScope::Global, None, now_ms())
        .expect("parse mcp json");

    let skip_report = store
        .update(visual_cx, |store, cx| {
            store.import_mcp_servers(parsed_skip, McpImportConflictStrategy::Skip, cx)
        })
        .await
        .expect("import with skip");
    assert_eq!(skip_report.imported_count, 1);
    assert_eq!(skip_report.skipped_count, 1);
    assert_eq!(store.read_with(visual_cx, |s, _| s.mcp_servers().len()), 2);
    let parsed_overwrite =
        parse_mcp_config_json(import_json, McpServerScope::Global, None, now_ms())
            .expect("parse mcp json overwrite");

    let overwrite_report = store
        .update(visual_cx, |store, cx| {
            store.import_mcp_servers(parsed_overwrite, McpImportConflictStrategy::Overwrite, cx)
        })
        .await
        .expect("import with overwrite");
    assert_eq!(overwrite_report.updated_count, 2);

    store.update(visual_cx, |store, cx| {
        store
            .toggle_mcp_server_enabled(&saved_stdio.id, false, cx)
            .expect("toggle mcp disabled");
    });

    let hydrated_mcp = bridge
        .rehydrate_state_for_test()
        .await
        .expect("rehydrate mcp")
        .mcp_servers;
    assert_eq!(hydrated_mcp.len(), 2);
    assert!(
        hydrated_mcp
            .iter()
            .any(|srv| srv.id == saved_stdio.id && !srv.enabled)
    );

    store.update(visual_cx, |store, cx| {
        let deleted = store
            .delete_mcp_server(&saved_stdio.id, cx)
            .expect("delete mcp");
        assert!(deleted);
    });

    assert_eq!(store.read_with(visual_cx, |s, _| s.mcp_servers().len()), 1);

    // 3b. Shared Stdio-to-HTTP, hosted external HTTP, and shared idle shutdown preference persistence.
    let saved_hosted = store.update(visual_cx, |store, cx| {
        store.patch_preferences(
            AppPreferencesPatch {
                mcp_shared_idle_shutdown: Some(McpSharedIdleShutdown::TenMinutes),
                ..AppPreferencesPatch::default()
            },
            cx,
        );

        store
            .save_mcp_server(
                McpServerConfig {
                    id: McpServerId::from(String::new()),
                    name: "ida-hosted".to_string(),
                    scope: McpServerScope::Global,
                    workspace_id: None,
                    enabled: true,
                    updated_at_ms: now_ms(),
                    transport: McpTransportConfig::Http {
                        url: "http://127.0.0.1:8737/mcp".to_string(),
                        headers: Vec::new(),
                        launch: Some(McpManagedLaunch {
                            command: "uvx".to_string(),
                            args: vec![
                                "ida-mcp".to_string(),
                                "http".to_string(),
                                "--host".to_string(),
                                "127.0.0.1".to_string(),
                                "--port".to_string(),
                                "8737".to_string(),
                            ],
                            env: Vec::new(),
                        }),
                    },
                },
                cx,
            )
            .expect("save hosted http mcp")
    });

    let rehydrated = bridge
        .rehydrate_state_for_test()
        .await
        .expect("rehydrate hosted mcp and prefs");

    assert_eq!(
        rehydrated
            .persisted_app_state
            .preferences
            .mcp_shared_idle_shutdown,
        McpSharedIdleShutdown::TenMinutes
    );
    assert!(rehydrated.mcp_servers.iter().any(|srv| {
        srv.id == saved_hosted.id
            && matches!(
                &srv.transport,
                McpTransportConfig::Http {
                    url,
                    launch: Some(launch),
                    ..
                } if url == "http://127.0.0.1:8737/mcp" && launch.command == "uvx"
            )
    }));

    store.update(visual_cx, |store, cx| {
        let _ = store.delete_mcp_server(&saved_hosted.id, cx);
    });

    // 4. Diagnostics section: storage stats and orphan blob pruning.
    let _orphan = bridge
        .store_image_blob(b"orphan-image-bytes", "image/png")
        .expect("store orphan blob");

    settings_dialog.update(visual_cx, |d, cx| {
        d.set_section_for_test(SettingsSection::Diagnostics, cx);
    });
    visual_cx.run_until_parked();
    let bg = visual_cx.read(|cx| cx.background_executor().clone());
    let diag_before = bridge
        .storage_diagnostics_snapshot(&bg)
        .await
        .expect("diagnostics snapshot before prune");
    assert!(diag_before.blobs.count >= 1);
    assert!(diag_before.db.workspace_count >= 1);

    let prune_result = bridge
        .prune_orphan_blobs_on(&bg)
        .await
        .expect("prune orphan blobs");
    assert!(prune_result.pruned_count >= 1);
    let diag_after = bridge
        .storage_diagnostics_snapshot(&bg)
        .await
        .expect("diagnostics snapshot after prune");
    assert_eq!(diag_after.blobs.count, 0);
}

#[gpui::test]
async fn terminal_settings_profiles_scroll_does_not_scroll_outer_dialog(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");
    init_test_app(cx);
    let (view, visual_cx) = mount_main_view(bridge, cx);

    let (store, overlays, settings_dialog) = view.read_with(visual_cx, |main_view, _| {
        (
            main_view.state().clone(),
            main_view.overlays().clone(),
            main_view.settings_dialog().clone(),
        )
    });

    let profiles: Vec<TerminalProfile> = (0..16)
        .map(|idx| TerminalProfile {
            id: TerminalProfileId::from(format!("profile-{idx}")),
            name: format!("Shell Profile {idx}"),
            command: "/bin/sh".to_string(),
            args: Vec::new(),
            starting_directory: None,
            env: BTreeMap::new(),
            icon: TerminalProfileIcon::Terminal,
            hidden: false,
            source: TerminalProfileSource::Detected,
            color_scheme_id: None,
        })
        .collect();

    store.update(visual_cx, |store, cx| {
        store.set_detected_terminal_profiles(profiles, cx);
    });
    overlays.update(visual_cx, |o, cx| o.open_settings(cx));
    settings_dialog.update(visual_cx, |dialog, cx| {
        dialog.set_section_for_test(SettingsSection::Terminal, cx);
    });
    visual_cx.run_until_parked();

    let terminal_panel = settings_dialog.update(visual_cx, |d, cx| d.terminal_panel_for_test(cx));
    let rail_bounds = visual_cx
        .debug_bounds("terminal-profiles-rail-scroll")
        .expect("terminal-profiles-rail-scroll rendered");
    let outer_max = settings_dialog.read_with(visual_cx, |d, _| d.scroll_max_y_for_test());
    let rail_max = terminal_panel.read_with(visual_cx, |p, _| p.rail_scroll_max_y_for_test());
    assert!(outer_max > 0.0, "outer settings scroll must overflow");
    assert!(rail_max > 0.0, "profiles rail must overflow");
    let scroll_point = point(rail_bounds.center().x, rail_bounds.top() + px(24.0));

    let wheel_down = |vcx: &mut VisualTestContext, dy: f32| {
        vcx.simulate_event(ScrollEvent {
            position: scroll_point,
            delta: ScrollDelta::Pixels(point(px(0.0), px(dy))),
            modifiers: Modifiers::default(),
            touch_phase: TouchPhase::Moved,
            source: ScrollSource::default(),
        });

        vcx.run_until_parked();
    };

    // Scrolling inside the Profiles rail must scroll only the inner rail, not the outer dialog.
    wheel_down(visual_cx, -40.0);
    let rail_offset_1 =
        terminal_panel.read_with(visual_cx, |p, _| p.rail_scroll_offset_y_for_test());
    let outer_offset_1 = settings_dialog.read_with(visual_cx, |d, _| d.scroll_offset_y_for_test());
    assert!(
        rail_offset_1 < -1.0,
        "profiles rail should scroll down, got {rail_offset_1}"
    );
    assert!(
        outer_offset_1.abs() < 0.5,
        "outer settings dialog must not scroll while profiles rail consumes wheel, got {outer_offset_1}"
    );

    // Reaching the bottom of the Profiles rail still consumes that delta; the next scroll chains.
    wheel_down(visual_cx, -(rail_max + 200.0));
    let outer_offset_at_edge =
        settings_dialog.read_with(visual_cx, |d, _| d.scroll_offset_y_for_test());
    assert!(
        outer_offset_at_edge.abs() < 0.5,
        "outer dialog must remain still on the wheel event that reaches the rail boundary"
    );

    wheel_down(visual_cx, -40.0);
    let outer_offset_after_chain =
        settings_dialog.read_with(visual_cx, |d, _| d.scroll_offset_y_for_test());
    assert!(
        outer_offset_after_chain < -1.0,
        "outer settings dialog should scroll once profiles rail is already at bottom, got {outer_offset_after_chain}"
    );
}

#[gpui::test]
async fn remote_settings_pair_ios_button_stays_within_card_bounds(cx: &mut TestAppContext) {
    use nmd_base::id::DeviceId;
    use nmd_remote_core::protocol::{
        RemoteHostStatus, RemoteRelayConfigSummary, RemoteRelayStatus,
    };

    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");
    init_test_app(cx);
    let (view, visual_cx) = mount_main_view(bridge, cx);
    let (overlays, settings_dialog) = view.read_with(visual_cx, |v, _| {
        (v.overlays().clone(), v.settings_dialog().clone())
    });
    overlays.update(visual_cx, |o, cx| o.open_settings(cx));
    let remote_panel = settings_dialog.update(visual_cx, |dialog, cx| {
        dialog.set_section_for_test(SettingsSection::Remote, cx);
        dialog.remote_panel_for_test(cx)
    });

    remote_panel.update(visual_cx, |panel, cx| {
        panel.set_status_for_test(
            RemoteHostStatus {
                enabled: false,
                host_id: DeviceId::from("HOST-1234-5678"),
                device_name: "Dev Machine".to_string(),
                lan_enabled: true,
                lan_port: 8765,
                lan_announce: true,
                lan_addresses: Vec::new(),
                lan_wt_active: false,
                lan_wt_cert_hashes: Vec::new(),
                lan_wss_urls: Vec::new(),
                web_app_url: None,
                relay: RemoteRelayConfigSummary {
                    status: RemoteRelayStatus::Disabled,
                    url: None,
                    has_access_key: false,
                    last_error: None,
                    fallback_url: None,
                    fallback_status: RemoteRelayStatus::Disabled,
                    fallback_last_error: None,
                },
                paired_devices: Vec::new(),
                active_pairing: None,
            },
            cx,
        );
    });

    visual_cx.run_until_parked();
    let modal_bounds = visual_cx
        .debug_bounds("modal-card:settings-modal")
        .expect("settings modal card bounds");
    let row_bounds = visual_cx
        .debug_bounds("remote-pair-idle-row")
        .expect("remote-pair-idle-row bounds");
    let button_bounds = visual_cx
        .debug_bounds("remote-show-qr-slot")
        .expect("remote-show-qr-slot bounds");

    assert!(
        row_bounds.right() <= modal_bounds.right() - px(23.0),
        "Pair iOS Device row right {:?} must fit inside modal content right {:?}",
        row_bounds.right(),
        modal_bounds.right() - px(24.0)
    );
    assert!(
        button_bounds.left() >= row_bounds.left(),
        "Show Pairing QR Code button left {:?} must stay inside row left {:?}",
        button_bounds.left(),
        row_bounds.left()
    );
    assert!(
        button_bounds.right() <= row_bounds.right() - px(15.0),
        "Show Pairing QR Code button right {:?} must stay inside row right {:?} with padding",
        button_bounds.right(),
        row_bounds.right()
    );
}

#[gpui::test]
async fn provider_settings_custom_api_endpoint_and_key_persist_encrypted_and_clear(
    cx: &mut TestAppContext,
) {
    init_test_app(cx);
    let data_dir = TempDir::new().expect("data dir");
    let bridge = AppRuntime::open_in_memory(data_dir.path()).expect("open runtime");

    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);

    let (overlays, settings_dialog) = view.read_with(visual_cx, |main_view, _| {
        (
            main_view.overlays().clone(),
            main_view.settings_dialog().clone(),
        )
    });

    overlays.update(visual_cx, |overlays, cx| {
        overlays.open_settings(cx);
    });
    let panel = settings_dialog.update(visual_cx, |dlg, cx| {
        dlg.set_section_for_test(SettingsSection::Providers, cx);
        dlg.providers_panel_for_test(cx)
    });
    visual_cx.run_until_parked();

    // Select Codex provider and configure Custom API endpoint + Custom API key.
    let codex_id = ProviderId::from("codex");
    panel.update(visual_cx, |panel, cx| {
        panel.select_provider_for_test(codex_id.clone(), cx);
    });
    visual_cx.run_until_parked();

    visual_cx.update(|window, cx| {
        panel.update(cx, |panel, cx| {
            panel.set_api_endpoint_input_for_test("https://custom-codex.example/v1", window, cx);
            panel.set_api_key_input_for_test("sk-custom-codex-secret", window, cx);
        });
    });

    visual_cx.run_until_parked();

    // Switch to another provider to trigger auto-save flush.
    panel.update(visual_cx, |panel, cx| {
        panel.select_provider_for_test(ProviderId::from("claude"), cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            view.read_with(vcx, |main_view, cx| {
                main_view
                    .state()
                    .read(cx)
                    .provider_by_id(&codex_id)
                    .is_some_and(|p| {
                        p.options.custom_api_endpoint() == "https://custom-codex.example/v1"
                    })
            })
        })
        .await,
        "switching provider should persist custom API endpoint"
    );

    let saved_codex = view.read_with(visual_cx, |main_view, cx| {
        main_view
            .state()
            .read(cx)
            .provider_by_id(&codex_id)
            .cloned()
            .expect("codex present")
    });

    assert_eq!(
        saved_codex.options.custom_api_endpoint(),
        "https://custom-codex.example/v1"
    );

    let saved_api = saved_codex
        .options
        .custom_api()
        .expect("custom_api persisted");
    assert!(
        saved_api.plaintext_key().is_none(),
        "plaintext custom API key must be redacted in client store"
    );
    assert!(saved_api.is_redacted());

    // Return to Codex, edit unrelated field (binary path), and verify saved API key stays redacted.
    panel.update(visual_cx, |panel, cx| {
        panel.select_provider_for_test(codex_id.clone(), cx);
    });
    visual_cx.run_until_parked();

    visual_cx.update(|window, cx| {
        panel.update(cx, |panel, cx| {
            panel.set_binary_path_input_for_test("codex-custom", window, cx);
        });
    });

    visual_cx.run_until_parked();
    overlays.update(visual_cx, |overlays, cx| {
        overlays.dismiss_dialogs(cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            view.read_with(vcx, |main_view, cx| {
                matches!(
                    main_view
                        .state()
                        .read(cx)
                        .provider_by_id(&codex_id)
                        .map(|p| &p.options),
                    Some(ProviderOptions::Codex(opts)) if opts.binary_path == "codex-custom"
                )
            })
        })
        .await,
        "dismissing settings dialog should flush binary_path edit"
    );

    let codex_after_edit = view.read_with(visual_cx, |main_view, cx| {
        main_view
            .state()
            .read(cx)
            .provider_by_id(&codex_id)
            .cloned()
            .expect("codex present")
    });

    assert_eq!(
        codex_after_edit.options.custom_api_endpoint(),
        "https://custom-codex.example/v1"
    );
    assert!(
        codex_after_edit
            .options
            .custom_api()
            .is_some_and(ProviderApiConfig::is_redacted),
        "unrelated text edit must preserve encrypted custom API key"
    );
}

#[gpui::test]
async fn provider_settings_protocol_override_persists_and_shows_fallback_warning_banner(
    cx: &mut TestAppContext,
) {
    use nmd_protocol::provider::ProviderApiProtocol;

    use crate::app_state::ProviderModelNotice;

    init_test_app(cx);
    let data_dir = TempDir::new().expect("data dir");
    let bridge = AppRuntime::open_in_memory(data_dir.path()).expect("open runtime");

    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);

    let (overlays, settings_dialog, store) = view.read_with(visual_cx, |main_view, _| {
        (
            main_view.overlays().clone(),
            main_view.settings_dialog().clone(),
            main_view.state().clone(),
        )
    });

    overlays.update(visual_cx, |overlays, cx| {
        overlays.open_settings(cx);
    });
    let panel = settings_dialog.update(visual_cx, |dlg, cx| {
        dlg.set_section_for_test(SettingsSection::Providers, cx);
        dlg.providers_panel_for_test(cx)
    });

    visual_cx.run_until_parked();
    let codex_id = ProviderId::from("codex");
    panel.update(visual_cx, |panel, cx| {
        panel.select_provider_for_test(codex_id.clone(), cx);
    });
    visual_cx.run_until_parked();

    visual_cx.update(|window, cx| {
        panel.update(cx, |panel, cx| {
            panel.set_api_endpoint_input_for_test("https://anthropic-proxy.example", window, cx);
            panel.set_api_protocol_for_test(Some(ProviderApiProtocol::Anthropic), cx);
        });
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            store.read_with(vcx, |store, _| {
                store.provider_by_id(&codex_id).is_some_and(|p| {
                    p.options.custom_api_protocol() == Some(ProviderApiProtocol::Anthropic)
                        && p.options.custom_api_endpoint() == "https://anthropic-proxy.example"
                })
            })
        })
        .await,
        "protocol override and endpoint should persist in store"
    );

    // Setting a fallback notice surfaces the warning banner inside the Models section without
    // bumping data_revision, settings_revision, or providers_revision.
    let (data_rev_before, settings_rev_before, providers_rev_before) =
        store.read_with(visual_cx, |store, _| {
            (
                store.data_revision(),
                store.settings_revision(),
                store.providers_revision(),
            )
        });

    store.update(visual_cx, |store, cx| {
        store.set_provider_model_notice(
            codex_id.clone(),
            Some(ProviderModelNotice::FallbackWarning("HTTP 404".to_string())),
            cx,
        );
    });

    visual_cx.run_until_parked();

    assert_eq!(
        store.read_with(visual_cx, |store, _| (
            store.data_revision(),
            store.settings_revision(),
            store.providers_revision()
        )),
        (data_rev_before, settings_rev_before, providers_rev_before),
        "updating a model discovery notice must stay isolated from data/settings/providers revisions"
    );

    assert!(
        visual_cx
            .debug_bounds("provider-models-fallback-warning")
            .is_some(),
        "fallback warning banner should render when endpoint model fetch falls back to CLI"
    );

    // Clearing the notice removes the banner.
    store.update(visual_cx, |store, cx| {
        store.set_provider_model_notice(codex_id.clone(), None, cx);
    });
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("provider-models-fallback-warning")
            .is_none(),
        "clearing fallback warning should hide the banner"
    );
}

#[gpui::test]
async fn provider_env_editor_uses_preset_select_and_type_dropdown_after_checkbox(
    cx: &mut TestAppContext,
) {
    init_test_app(cx);
    let data_dir = TempDir::new().expect("data dir");
    let bridge = AppRuntime::open_in_memory(data_dir.path()).expect("open runtime");

    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);

    let (overlays, settings_dialog) = view.read_with(visual_cx, |main_view, _| {
        (
            main_view.overlays().clone(),
            main_view.settings_dialog().clone(),
        )
    });

    overlays.update(visual_cx, |overlays, cx| {
        overlays.open_settings(cx);
    });
    let panel = settings_dialog.update(visual_cx, |dlg, cx| {
        dlg.set_section_for_test(SettingsSection::Providers, cx);
        dlg.providers_panel_for_test(cx)
    });

    visual_cx.run_until_parked();
    let claude_id = ProviderId::from("claude");
    panel.update(visual_cx, |panel, cx| {
        panel.select_provider_for_test(claude_id.clone(), cx);
    });
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("env-preset-select-Provider")
            .is_some(),
        "quick-add preset dropdown must render"
    );
    assert!(
        visual_cx.debug_bounds("env-preset-add-Provider").is_some(),
        "quick-add plus button must render beside the preset dropdown"
    );
    assert!(
        visual_cx.debug_bounds("env-preset-Provider-0").is_none(),
        "legacy quick-add chip buttons must be removed"
    );

    // Select the second Claude preset (ANTHROPIC_AUTH_TOKEN) and add it via the quick-add action.
    panel.update(visual_cx, |panel, cx| {
        panel.select_env_preset_for_test(1, cx);
        panel.add_selected_env_preset_for_test(cx);
    });
    visual_cx.run_until_parked();
    let row_ids = panel.read_with(visual_cx, |panel, _| panel.provider_env_row_ids_for_test());
    assert_eq!(row_ids.len(), 1);
    let row_id = row_ids[0].clone();

    assert!(
        visual_cx
            .debug_bounds("env-table-header-Provider")
            .is_some(),
        "env table header must render when rows exist"
    );

    let checkbox_bounds = visual_cx
        .debug_bounds("env-checkbox-row-0")
        .expect("checkbox bounds");

    let type_bounds = visual_cx
        .debug_bounds("env-type-row-0")
        .expect("type select bounds");
    let name_bounds = visual_cx
        .debug_bounds("env-name-row-0")
        .expect("name input bounds");
    assert!(
        checkbox_bounds.right() <= type_bounds.left() && type_bounds.right() <= name_bounds.left(),
        "Type dropdown must sit between the left checkbox and name input (cb={checkbox_bounds:?}, type={type_bounds:?}, name={name_bounds:?})"
    );

    // Switch Type to Unset and verify persistence, then switch back to Set.
    panel.update(visual_cx, |panel, cx| {
        panel.set_env_row_unset_for_test(&row_id, true, cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            view.read_with(vcx, |main_view, cx| {
                main_view
                    .state()
                    .read(cx)
                    .provider_by_id(&claude_id)
                    .is_some_and(|p| {
                        p.env
                            .iter()
                            .any(|e| e.name == "ANTHROPIC_AUTH_TOKEN" && e.unset == Some(true))
                    })
            })
        })
        .await,
        "unset env toggle should persist to store"
    );

    let env_after_unset = view.read_with(visual_cx, |main_view, cx| {
        main_view
            .state()
            .read(cx)
            .provider_by_id(&claude_id)
            .expect("claude present")
            .env
            .clone()
    });
    assert_eq!(env_after_unset.len(), 1);
    assert_eq!(env_after_unset[0].name, "ANTHROPIC_AUTH_TOKEN");
    assert_eq!(env_after_unset[0].unset, Some(true));

    panel.update(visual_cx, |panel, cx| {
        panel.set_env_row_unset_for_test(&row_id, false, cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            view.read_with(vcx, |main_view, cx| {
                main_view
                    .state()
                    .read(cx)
                    .provider_by_id(&claude_id)
                    .is_some_and(|p| {
                        p.env
                            .iter()
                            .any(|e| e.name == "ANTHROPIC_AUTH_TOKEN" && e.unset.is_none())
                    })
            })
        })
        .await,
        "clearing unset env toggle should persist to store"
    );

    let env_after_set = view.read_with(visual_cx, |main_view, cx| {
        main_view
            .state()
            .read(cx)
            .provider_by_id(&claude_id)
            .expect("claude present")
            .env
            .clone()
    });
    assert_eq!(env_after_set.len(), 1);
    assert_eq!(env_after_set[0].unset, None);
}

#[gpui::test]
async fn settings_chat_recap_panel_loads_metrics_across_day_week_and_month(
    cx: &mut TestAppContext,
) {
    use nmd_base::id::ToolCallId;
    use nmd_protocol::chat::{
        AssistantMessageItem, ThoughtItem, ToolCallItem, ToolCallStatus, ToolCallType,
        TranscriptItem, UserMessageItem,
    };
    use nmd_protocol::chat_recap::RecapGranularity;

    let temp_dir = TempDir::new().expect("temp data dir");
    let ws_dir = TempDir::new().expect("workspace dir");
    let ws_path = ws_dir.path().to_string_lossy().to_string();
    let now = now_ms();

    {
        let ws_path_seed = ws_path.clone();

        let (db, ()) = Database::open_and_hydrate(temp_dir.path().join("nmd.sqlite"), move |db| {
            let ws = WorkspaceConfig {
                id: WorkspaceId::from("ws-recap"),
                name: "RecapRepo".to_string(),
                root_path: ws_path_seed.clone(),
                additional_dirs: Vec::new(),
                trust_policy: None,
                default_provider_id: None,
                workspace_type: WorkspaceType::Standard,
                bot_id: None,
                temporary: false,
                pinned: false,
                created_at_ms: now,
                updated_at_ms: now,
            };
            db.upsert_workspace(&ws, None)?;

            let chat_a = ChatRecord {
                chat_id: ChatId::from("chat-recap-a"),
                workspace_id: ws.id.clone(),
                provider_id: None,
                provider_type: ProviderType::Claude,
                external_chat_id: ExternalChatId::from("ext-recap-a"),
                cwd: ws_path_seed.clone(),
                title: "Implement Chat Recap".to_string(),
                custom_title: None,
                lifecycle: ChatLifecycle::Open,
                hibernated: false,
                pinned: false,
                chat_type: ChatType::Main,
                parent_chat_id: None,
                forked_from_turn: None,
                forked_from_item_id: None,
                pending_handoff_text: None,
                tab_order: 0,
                last_mode_id: None,
                last_model_id: Some("claude-sonnet-4-5".to_string()),
                last_thought_level: None,
                usage: None,
                plan: Vec::new(),
                backend_meta: ChatBackendMeta::default(),
                created_at_ms: now,
                updated_at_ms: now,
                last_activity_at_ms: Some(now),
                archived_at_ms: None,
            };

            let chat_b = ChatRecord {
                chat_id: ChatId::from("chat-recap-b"),
                workspace_id: ws.id.clone(),
                provider_id: None,
                provider_type: ProviderType::Codex,
                external_chat_id: ExternalChatId::from("ext-recap-b"),
                cwd: ws_path_seed,
                title: "Verify storage tests".to_string(),
                custom_title: None,
                lifecycle: ChatLifecycle::Closed,
                hibernated: false,
                pinned: false,
                chat_type: ChatType::Main,
                parent_chat_id: None,
                forked_from_turn: None,
                forked_from_item_id: None,
                pending_handoff_text: None,
                tab_order: 1,
                last_mode_id: None,
                last_model_id: Some("gpt-5.3-codex".to_string()),
                last_thought_level: None,
                usage: None,
                plan: Vec::new(),
                backend_meta: ChatBackendMeta::default(),
                created_at_ms: now,
                updated_at_ms: now,
                last_activity_at_ms: Some(now),
                archived_at_ms: None,
            };

            db.upsert_chat(&chat_a)?;
            db.upsert_chat(&chat_b)?;

            db.append_transcript_items(
                &chat_a.chat_id,
                0,
                &[
                    TranscriptItem::UserMessage(Box::new(UserMessageItem {
                        id: TranscriptItemId::from("u-a1"),
                        turn: 1,
                        text: "你好世界".to_string(),
                        attachments: Vec::new(),
                        references: None,
                        created_at_ms: now,
                    })),
                    TranscriptItem::Thought(Box::new(ThoughtItem {
                        id: TranscriptItemId::from("th-a1"),
                        turn: 1,
                        text: "思考文本不计入输出".to_string(),
                        streaming: false,
                        created_at_ms: now,
                    })),
                    TranscriptItem::ToolCall(Box::new(ToolCallItem {
                        id: TranscriptItemId::from("tc-a1"),
                        turn: 1,
                        tool_call_id: ToolCallId::from("call-a1"),
                        name: "edit_file".to_string(),
                        title: "Edit file".to_string(),
                        tool_type: ToolCallType::Edit,
                        status: ToolCallStatus::Completed,
                        locations: Vec::new(),
                        diffs: None,
                        images: None,
                        html_render: None,
                        input_text: None,
                        output_text: None,
                        exit_code: None,
                        created_at_ms: now,
                    })),
                    TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
                        id: TranscriptItemId::from("a-a1"),
                        turn: 1,
                        text: "已完成实现".to_string(),
                        images: None,
                        async_questions: None,
                        streaming: false,
                        created_at_ms: now,
                    })),
                ],
            )?;

            db.append_transcript_items(
                &chat_b.chat_id,
                0,
                &[
                    TranscriptItem::UserMessage(Box::new(UserMessageItem {
                        id: TranscriptItemId::from("u-b1"),
                        turn: 1,
                        text: "check".to_string(),
                        attachments: Vec::new(),
                        references: None,
                        created_at_ms: now,
                    })),
                    TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
                        id: TranscriptItemId::from("a-b1"),
                        turn: 1,
                        text: "passed!".to_string(),
                        images: None,
                        async_questions: None,
                        streaming: false,
                        created_at_ms: now,
                    })),
                ],
            )?;

            Ok(())
        })
        .expect("open sqlite");
        drop(db);
    }

    let bridge = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("open bridge");
    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge, cx);
    let (overlays, settings_dialog) = view.read_with(visual_cx, |v, _| {
        (v.overlays.clone(), v.settings_dialog.clone())
    });
    overlays.update(visual_cx, |o, cx| {
        o.open_settings(cx);
    });
    visual_cx.run_until_parked();
    settings_dialog.update(visual_cx, |dlg, cx| {
        dlg.set_section_for_test(SettingsSection::ChatRecap, cx);
    });

    let panel = settings_dialog.update(visual_cx, |dlg, cx| dlg.chat_recap_panel_for_test(cx));

    assert!(
        pump_until(visual_cx, |vcx| {
            panel.read_with(vcx, |p, _| p.snapshot_for_test().is_some())
        })
        .await,
        "ChatRecapSettingsPanel should load snapshot asynchronously"
    );

    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("settings-chat-recap-section")
            .is_some()
    );
    assert!(visual_cx.debug_bounds("chat-recap-kpi:prompts").is_some());
    assert!(visual_cx.debug_bounds("chat-recap-kpi:tools").is_some());
    assert!(visual_cx.debug_bounds("chat-recap-kpi:sessions").is_some());
    assert!(
        visual_cx
            .debug_bounds("chat-recap-kpi:top-harness")
            .is_some()
    );
    assert!(
        visual_cx
            .debug_bounds("chat-recap-kpi:input-chars")
            .is_some()
    );
    assert!(
        visual_cx
            .debug_bounds("chat-recap-kpi:output-chars")
            .is_some()
    );

    panel.read_with(visual_cx, |p, _| {
        let snap = p.snapshot_for_test().expect("loaded week snapshot");
        assert_eq!(snap.granularity, RecapGranularity::Week);
        assert_eq!(snap.buckets.len(), 7);
        assert_eq!(snap.summary.prompt_count, 2);
        assert_eq!(snap.summary.tool_call_count, 1);
        assert_eq!(snap.summary.active_session_count, 2);
        assert_eq!(snap.summary.input_chars, 9); // "你好世界" (4) + "check" (5)
        assert_eq!(snap.summary.output_chars, 12); // "已完成实现" (5) + "passed!" (7)
        assert_eq!(snap.summary.thought_chars, 9);
    });

    // Switch to Day (24 hourly buckets) and Month (28..31 daily buckets).
    panel.update(visual_cx, |p, cx| {
        p.set_granularity_for_test(RecapGranularity::Day, cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            panel.read_with(vcx, |p, _| {
                p.snapshot_for_test()
                    .is_some_and(|s| s.granularity == RecapGranularity::Day)
            })
        })
        .await
    );

    panel.read_with(visual_cx, |p, _| {
        assert_eq!(p.snapshot_for_test().unwrap().buckets.len(), 24);
    });
    panel.update(visual_cx, |p, cx| {
        p.set_granularity_for_test(RecapGranularity::Month, cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            panel.read_with(vcx, |p, _| {
                p.snapshot_for_test()
                    .is_some_and(|s| s.granularity == RecapGranularity::Month)
            })
        })
        .await
    );

    panel.read_with(visual_cx, |p, _| {
        let len = p.snapshot_for_test().unwrap().buckets.len();
        assert!((28..=31).contains(&len));
    });
}
