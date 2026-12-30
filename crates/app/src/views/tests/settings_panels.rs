use gpui::TestAppContext;
use nmd_base::id::ProviderId;
use nmd_protocol::provider::ProviderType;
use nmd_ui::system_font_catalog_snapshot;

use super::super::settings_dialog::SettingsSection;
use super::super::test_support::{AppTestHarness, pump_until};
use crate::app_runtime::AppRuntime;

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
    let snapshot = reopened
        .take_initial_shell_state()
        .expect("reload initial shell state");

    let persisted_gemini = snapshot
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

    let persisted_claude = snapshot
        .providers
        .iter()
        .find(|p| p.id == ProviderId::from("claude"))
        .expect("claude survived restart");
    assert_eq!(persisted_claude.name, "Claude Renamed");

    let persisted_global_token = snapshot
        .global_env
        .iter()
        .find(|entry| entry.name == "SHARED_API_TOKEN")
        .expect("global secret survived");
    assert_eq!(persisted_global_token.redacted, Some(true));
    assert!(persisted_global_token.value.is_empty());

    let persisted_no_proxy = snapshot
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
async fn settings_dialog_defers_system_font_scan_until_appearance_panel_activates(
    cx: &mut TestAppContext,
) {
    let mut h = AppTestHarness::new(cx);

    // Opening Settings on the default General section must not trigger a full system font scan.
    let settings_dialog = h.open_settings_section(SettingsSection::General);
    let (catalog_general, loading_general) = h.visual_cx.read(system_font_catalog_snapshot);
    assert!(
        catalog_general.is_none() && !loading_general,
        "opening General settings must not trigger full system font enumeration"
    );

    // Switching to another section without FontSelect (e.g. Providers) must also keep it unloaded.
    settings_dialog.update(h.visual_cx, |dlg, cx| {
        dlg.set_section_for_test(SettingsSection::Providers, cx);
    });
    h.visual_cx.run_until_parked();
    let (catalog_providers, loading_providers) = h.visual_cx.read(system_font_catalog_snapshot);
    assert!(
        catalog_providers.is_none() && !loading_providers,
        "opening Providers settings must not trigger full system font enumeration"
    );

    // Activating Appearance (the only settings section hosting FontSelect controls) triggers load.
    settings_dialog.update(h.visual_cx, |dlg, cx| {
        dlg.set_section_for_test(SettingsSection::Appearance, cx);
    });

    assert!(
        pump_until(h.visual_cx, |vcx| {
            vcx.read(|cx| {
                let (catalog, loading) = system_font_catalog_snapshot(cx);
                catalog.is_some() && !loading
            })
        })
        .await,
        "activating Appearance settings must load the system font catalog"
    );
}
