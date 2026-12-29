use gpui::TestAppContext;
use nmd_base::FieldPatch;
use nmd_base::id::ProviderId;
use nmd_protocol::provider::ProviderType;
use nmd_storage::preferences::AppPreferencesPatch;
use nmd_storage::provider::ProviderApiConfig;

use super::super::settings_dialog::SettingsSection;
use super::super::test_support::{AppTestHarness, pump_until};
use crate::app_runtime::AppRuntime;
use crate::app_state::ActiveSurface;

#[gpui::test]
async fn settings_dialog_opens_as_modal_and_persists_preferences(cx: &mut TestAppContext) {
    let mut h = AppTestHarness::disk(cx);
    let store = h.store();
    let overlays = h.overlays();
    let settings_dialog = h.open_settings_section(SettingsSection::General);

    // Opening Settings as a modal must not replace the workspace surface or pollute nav history.
    assert_eq!(
        h.view
            .read_with(h.visual_cx, |main_view, cx| main_view.active_surface(cx)),
        ActiveSurface::Workspace
    );
    assert!(!store.read_with(h.visual_cx, |store, _| store.can_go_back()));

    let modal_bounds = h
        .bounds("modal-card:settings-modal")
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
        h.bounds("settings-merge-provider-skills").is_some(),
        "Provider slash skill merge toggle should render under General"
    );

    settings_dialog.update(h.visual_cx, |dialog, cx| {
        dialog.set_section_for_test(SettingsSection::Appearance, cx);
    });
    h.visual_cx.run_until_parked();
    let accent_row_bounds = h
        .bounds("settings-accent-row")
        .expect("accent row should render in Appearance");
    let accent_select_bounds = h
        .bounds("settings-accent-select")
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

    store.update(h.visual_cx, |store, cx| {
        store.update_prefs(
            |p| p.accent_color = FieldPatch::Set("#8B5CF6".to_string()),
            cx,
        );
    });

    h.visual_cx.run_until_parked();

    let select_y_after = f32::from(
        h.bounds("settings-accent-select")
            .expect("accent dropdown after custom accent")
            .origin
            .y,
    );

    assert!(
        (select_y_after - select_y_before).abs() < 0.01,
        "selecting an accent color must not shift dropdown vertically: before={select_y_before}, after={select_y_after}"
    );

    assert!(
        !store.read_with(h.visual_cx, |s, _| {
            s.preferences().monitor_external_session_changes
        }),
        "external session change monitoring must default to off"
    );

    store.update(h.visual_cx, |store, cx| {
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

    overlays.update(h.visual_cx, |overlays, cx| {
        overlays.dismiss_dialogs(cx);
    });
    h.visual_cx.run_until_parked();
    assert!(!overlays.read_with(h.visual_cx, |overlays, _| overlays.is_settings_open()));
    assert!(!overlays.read_with(h.visual_cx, |overlays, _| overlays.is_settings_mounted()));
    h.runtime.flush_db().await;

    let hydrated = h.rehydrate_from_disk();
    let prefs = hydrated.persisted_app_state.preferences;
    assert!(!prefs.auto_pre_trust_workspaces);
    assert!(prefs.merge_provider_skills_in_slash);
    assert!(prefs.monitor_external_session_changes);
    assert!(prefs.notify_on_turn_complete);
    assert!(!prefs.notify_on_approval);
    assert!(prefs.reduce_motion);
}

#[gpui::test]
async fn settings_providers_wizard_secrets_global_env_and_restart_persistence(
    cx: &mut TestAppContext,
) {
    let mut h = AppTestHarness::disk(cx);
    let store = h.store();
    let overlays = h.overlays();
    let settings_dialog = h.open_settings_section(SettingsSection::Providers);
    let panel = settings_dialog.update(h.visual_cx, |dlg, cx| dlg.providers_panel_for_test(cx));
    h.visual_cx.run_until_parked();

    // 1. Create a custom ACP provider via wizard.
    panel.update(h.visual_cx, |panel, cx| {
        panel.create_acp_provider_for_test("gemini-cli", "My Gemini", cx);
    });

    assert!(
        pump_until(h.visual_cx, |vcx| {
            store.read_with(vcx, |s, _| {
                s.providers().iter().any(|p| p.name == "My Gemini")
            })
        })
        .await,
        "custom ACP provider must be persisted"
    );

    let created_id = store
        .read_with(h.visual_cx, |s, _| {
            s.providers()
                .iter()
                .find(|p| p.name == "My Gemini")
                .map(|p| p.id.clone())
        })
        .expect("custom ACP provider must be persisted");

    // 2. Import .env variables (discrete modal action) and verify immediate persistence + redaction.
    panel.update(h.visual_cx, |panel, cx| {
        panel.select_provider_for_test(created_id.clone(), cx);
        panel.import_dotenv_for_test(
            "export GEMINI_API_KEY=\"sk-gem-secret\"\nHTTP_PROXY=http://127.0.0.1:7890",
            cx,
        );
    });

    assert!(
        pump_until(h.visual_cx, |vcx| {
            store.read_with(vcx, |s, _| {
                s.provider_by_id(&created_id)
                    .is_some_and(|p| p.env.iter().any(|entry| entry.name == "GEMINI_API_KEY"))
            })
        })
        .await,
        "imported dotenv vars must persist"
    );

    // Verify client-side state receives redacted secret immediately without manual Save.
    let saved_provider = store.read_with(h.visual_cx, |s, _| {
        s.provider_by_id(&created_id)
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
    panel.update_in(h.visual_cx, |panel, window, cx| {
        panel.set_binary_path_input_for_test("gemini-custom-cmd", window, cx);
    });

    h.visual_cx.run_until_parked();

    let before_switch_cmd = store.read_with(h.visual_cx, |s, _| {
        s.provider_by_id(&created_id)
            .expect("provider present")
            .options
            .command
            .clone()
    });

    assert_ne!(
        before_switch_cmd, "gemini-custom-cmd",
        "text input edits must stay deferred while typing"
    );
    panel.update(h.visual_cx, |panel, cx| {
        panel.select_provider_for_test(ProviderId::from("claude"), cx);
    });

    assert!(
        pump_until(h.visual_cx, |vcx| {
            store.read_with(vcx, |s, _| {
                s.provider_by_id(&created_id).is_some_and(|p| {
                    p.ty() == ProviderType::Acp && p.options.command == "gemini-custom-cmd"
                })
            })
        })
        .await,
        "switching to another provider must auto-save pending text edits"
    );

    let after_switch_cmd = store.read_with(h.visual_cx, |s, _| {
        s.provider_by_id(&created_id)
            .expect("provider present")
            .options
            .command
            .clone()
    });

    assert_eq!(
        after_switch_cmd, "gemini-custom-cmd",
        "switching to another provider must auto-save pending text edits"
    );

    // 4. Edit Display Name on Claude and verify switching Settings section auto-saves it.
    panel.update_in(h.visual_cx, |panel, window, cx| {
        panel.set_display_name_input_for_test("Claude Renamed", window, cx);
    });

    h.visual_cx.run_until_parked();
    settings_dialog.update(h.visual_cx, |dlg, cx| {
        dlg.set_section_for_test(SettingsSection::General, cx);
    });

    assert!(
        pump_until(h.visual_cx, |vcx| {
            store.read_with(vcx, |s, _| {
                s.provider_by_id(&ProviderId::from("claude"))
                    .is_some_and(|p| p.name == "Claude Renamed")
            })
        })
        .await,
        "switching Settings section must auto-save pending text edits"
    );

    let claude_name_after_section = store.read_with(h.visual_cx, |s, _| {
        s.provider_by_id(&ProviderId::from("claude"))
            .expect("claude present")
            .name
            .clone()
    });

    assert_eq!(
        claude_name_after_section, "Claude Renamed",
        "switching Settings section must auto-save pending text edits"
    );

    // 5. Return to Providers, edit Claude executable path, and verify closing Settings auto-saves it.
    settings_dialog.update(h.visual_cx, |dlg, cx| {
        dlg.set_section_for_test(SettingsSection::Providers, cx);
    });

    panel.update_in(h.visual_cx, |panel, window, cx| {
        panel.set_binary_path_input_for_test("/opt/bin/claude-custom", window, cx);
    });

    h.visual_cx.run_until_parked();
    overlays.update(h.visual_cx, |overlays, cx| {
        overlays.dismiss_dialogs(cx);
    });

    assert!(
        pump_until(h.visual_cx, |vcx| {
            store.read_with(vcx, |s, _| {
                s.provider_by_id(&ProviderId::from("claude"))
                    .is_some_and(|p| {
                        p.ty() == ProviderType::Claude
                            && p.options.command == "/opt/bin/claude-custom"
                    })
            })
        })
        .await,
        "closing Settings dialog must auto-save pending text edits"
    );

    let claude_bin_after_close = store.read_with(h.visual_cx, |s, _| {
        s.provider_by_id(&ProviderId::from("claude"))
            .expect("claude present")
            .options
            .command
            .clone()
    });

    assert_eq!(
        claude_bin_after_close, "/opt/bin/claude-custom",
        "closing Settings dialog must auto-save pending text edits"
    );

    // 6. Reopen Settings, switch to Global Environment, import .env (immediate discrete save),
    //    edit a Global Env text value (deferred), then close the window to verify window-close flush.
    overlays.update(h.visual_cx, |overlays, cx| {
        overlays.open_settings(cx);
    });
    panel.update(h.visual_cx, |panel, cx| {
        panel.select_global_env_for_test(cx);
        panel.import_dotenv_for_test("SHARED_API_TOKEN=global-tok-99\nNO_PROXY=localhost", cx);
    });

    assert!(
        pump_until(h.visual_cx, |vcx| {
            store.read_with(vcx, |s, _| {
                s.global_env()
                    .iter()
                    .any(|entry| entry.name == "NO_PROXY" && entry.value == "localhost")
            })
        })
        .await,
        "global env dotenv import must persist"
    );

    panel.update_in(h.visual_cx, |panel, window, cx| {
        panel.set_global_env_row_value_for_test("NO_PROXY", "localhost,127.0.0.1", window, cx);
    });

    h.visual_cx.run_until_parked();

    let no_proxy_before_close = store.read_with(h.visual_cx, |s, _| {
        s.global_env()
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
    let AppTestHarness {
        temp_dir,
        runtime,
        view,
        visual_cx,
    } = h;

    visual_cx.update(|window, _| {
        window.remove_window();
    });
    drop(panel);
    drop(settings_dialog);
    drop(overlays);
    drop(store);
    drop(view);
    cx.run_until_parked();

    runtime.flush_db().await;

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
async fn provider_settings_custom_api_endpoint_and_key_persist_encrypted_and_clear(
    cx: &mut TestAppContext,
) {
    let mut h = AppTestHarness::new(cx);
    let store = h.store();
    let overlays = h.overlays();
    let settings_dialog = h.open_settings_section(SettingsSection::Providers);
    let panel = settings_dialog.update(h.visual_cx, |dlg, cx| dlg.providers_panel_for_test(cx));
    h.visual_cx.run_until_parked();

    // Select Codex provider and configure Custom API endpoint + Custom API key.
    let codex_id = ProviderId::from("codex");
    panel.update(h.visual_cx, |panel, cx| {
        panel.select_provider_for_test(codex_id.clone(), cx);
    });
    h.visual_cx.run_until_parked();

    panel.update_in(h.visual_cx, |panel, window, cx| {
        panel.set_api_endpoint_input_for_test("https://custom-codex.example/v1", window, cx);
        panel.set_api_key_input_for_test("sk-custom-codex-secret", window, cx);
    });

    h.visual_cx.run_until_parked();

    // Switch to another provider to trigger auto-save flush.
    panel.update(h.visual_cx, |panel, cx| {
        panel.select_provider_for_test(ProviderId::from("claude"), cx);
    });

    assert!(
        pump_until(h.visual_cx, |vcx| {
            store.read_with(vcx, |s, _| {
                s.provider_by_id(&codex_id).is_some_and(|p| {
                    p.options.custom_api_endpoint() == "https://custom-codex.example/v1"
                })
            })
        })
        .await,
        "switching provider should persist custom API endpoint"
    );

    let saved_codex = store.read_with(h.visual_cx, |s, _| {
        s.provider_by_id(&codex_id).cloned().expect("codex present")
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
    panel.update(h.visual_cx, |panel, cx| {
        panel.select_provider_for_test(codex_id.clone(), cx);
    });
    h.visual_cx.run_until_parked();

    panel.update_in(h.visual_cx, |panel, window, cx| {
        panel.set_binary_path_input_for_test("codex-custom", window, cx);
    });

    h.visual_cx.run_until_parked();
    overlays.update(h.visual_cx, |overlays, cx| {
        overlays.dismiss_dialogs(cx);
    });

    assert!(
        pump_until(h.visual_cx, |vcx| {
            store.read_with(vcx, |s, _| {
                s.provider_by_id(&codex_id).is_some_and(|p| {
                    p.ty() == ProviderType::Codex && p.options.command == "codex-custom"
                })
            })
        })
        .await,
        "dismissing settings dialog should flush binary_path edit"
    );

    let codex_after_edit = store.read_with(h.visual_cx, |s, _| {
        s.provider_by_id(&codex_id).cloned().expect("codex present")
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
