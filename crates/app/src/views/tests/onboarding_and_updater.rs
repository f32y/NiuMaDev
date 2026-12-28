use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use gpui::TestAppContext;
use nmd_base::id::ProviderId;
use nmd_chat::runtime::AgentClientFactory;
use nmd_protocol::chat::ChatPhase;
use nmd_protocol::provider::{DiscoveredProviderModel, ProviderType};
use nmd_protocol::state::UpdateChannel;
use nmd_storage::preferences::AppPreferencesPatch;
use nmd_ui::{OverlayMotion, ToastTone};
#[cfg(not(windows))]
use nmd_updater::InstallError;
#[cfg(windows)]
use nmd_updater::install_zip_package;
use parking_lot::Mutex;
use tempfile::TempDir;

use super::super::test_support::{AppTestHarness, pump_until};
#[cfg(windows)]
use crate::app_identity::{APP_WINDOWS_PACKAGE_LAYOUT, WINDOWS_EXECUTABLE_NAME};
use crate::app_runtime::AppRuntime;
use crate::update::tests::{
    DynamicMockUpdateFeedState, build_mock_update_zip, spawn_dynamic_mock_update_feed_server,
    test_updater_config,
};
use crate::update::{AppUpdateStatus, UpdateErrorType, UpdaterController, UpdaterRuntimeConfig};
use crate::views::onboarding_dialog::{OnboardingMode, OnboardingStep};
use crate::window::TITLEBAR_HEIGHT;

struct UpdaterUiSetup {
    updates_dir: PathBuf,
    install_dir: PathBuf,
    config: UpdaterRuntimeConfig,
    server_state: Arc<Mutex<DynamicMockUpdateFeedState>>,
}

fn mount_updater_ui_harness<'a>(
    cx: &'a mut TestAppContext,
    version: &str,
    exe_bytes: &[u8],
    install_subdir: &str,
    create_install_dir: bool,
    raw: bool,
) -> (AppTestHarness<'a>, UpdaterUiSetup) {
    let install_name = install_subdir.to_string();

    let mut builder = AppTestHarness::builder()
        .disk_db()
        .with_updater_config(move |root| {
            test_updater_config(
                root.join("updates"),
                root.join(&install_name),
                "http://127.0.0.1:1",
            )
        });

    if raw {
        builder = builder.raw();
    }

    let h = builder.mount(cx);
    let updates_dir = h.temp_dir.path().join("updates");
    let install_dir = h.temp_dir.path().join(install_subdir);

    if create_install_dir {
        fs::create_dir_all(&install_dir).expect("create install dir");
    }

    let zip_bytes = build_mock_update_zip(exe_bytes);

    let (feed_base_url, server_state) = h.visual_cx.update(|_w, app| {
        spawn_dynamic_mock_update_feed_server(version, vec![(version, zip_bytes)], app)
    });
    let config = test_updater_config(updates_dir.clone(), install_dir.clone(), feed_base_url);

    (
        h,
        UpdaterUiSetup {
            updates_dir,
            install_dir,
            config,
            server_state,
        },
    )
}

#[gpui::test]
async fn settings_about_renders_actions_and_persists_update_preferences(cx: &mut TestAppContext) {
    let mut h = AppTestHarness::disk(cx);
    let store = h.store();
    let overlays = h.overlays();
    overlays.update(h.visual_cx, |overlays, cx| {
        overlays.open_settings(cx);
    });
    h.park();
    h.click("settings-nav-item:About");

    assert!(h.bounds("settings-about-panel").is_some());
    assert!(h.bounds("settings-about-identity").is_some());
    assert!(h.bounds("about-copy-system-info").is_none());
    assert!(h.bounds("about-open-data-dir").is_none());

    overlays.update(h.visual_cx, |overlays, cx| {
        overlays.push_toast(ToastTone::Success, "Saved", None, cx);
    });
    h.park();

    let toast_bounds = h
        .bounds("toast-viewport")
        .expect("pushing a toast should display the toast viewport");
    assert!(
        f32::from(toast_bounds.origin.x) > 500.0,
        "toast viewport should anchor on the right side, got {toast_bounds:?}"
    );
    assert!(
        f32::from(toast_bounds.origin.y) >= TITLEBAR_HEIGHT
            && f32::from(toast_bounds.origin.y) < TITLEBAR_HEIGHT + 40.0,
        "toast viewport should anchor at top-right below the titlebar, got {toast_bounds:?}"
    );

    store.update(h.visual_cx, |store, cx| {
        store.patch_preferences(
            AppPreferencesPatch {
                auto_check_updates: Some(false),
                update_channel: Some(UpdateChannel::Nightly),
                ..AppPreferencesPatch::default()
            },
            cx,
        );
    });

    h.park();
    h.runtime.flush_db().await;

    let hydrated = h.rehydrate_from_disk();
    assert!(!hydrated.persisted_app_state.preferences.auto_check_updates);
    assert_eq!(
        hydrated.persisted_app_state.preferences.update_channel,
        UpdateChannel::Nightly
    );
}

#[gpui::test]
async fn updater_mock_flow_downloads_waits_for_busy_chat_and_installs_when_idle(
    cx: &mut TestAppContext,
) {
    #[cfg(windows)]
    let mock_binary_name = WINDOWS_EXECUTABLE_NAME;
    #[cfg(not(windows))]
    let mock_binary_name = "NiuMaDev";

    let (mut h, mut setup) =
        mount_updater_ui_harness(cx, "3.0.1", b"updated-v3-0-1-exe", "install", true, false);
    let workspace_dir = h.temp_dir.path().join("workspace");
    fs::create_dir_all(&workspace_dir).expect("create workspace dir");
    fs::write(setup.install_dir.join(mock_binary_name), b"old-v3-exe").expect("seed old exe");

    let installed_archive = Arc::new(Mutex::new(None::<PathBuf>));
    let installed_capture = Arc::clone(&installed_archive);
    let staging_dir = setup.updates_dir.join("staging");

    setup.config.install_hook = Some(Arc::new(move |archive, target_install| {
        #[cfg(windows)]
        install_zip_package(
            archive,
            &staging_dir,
            target_install,
            &APP_WINDOWS_PACKAGE_LAYOUT,
        )?;

        #[cfg(not(windows))]
        {
            let _ = &staging_dir;
            fs::copy(archive, target_install.join(mock_binary_name))
                .map_err(|err| InstallError::Install(err.to_string()))?;
        }

        *installed_capture.lock() = Some(archive.to_path_buf());

        Ok(())
    }));

    let store = h.store();
    let updater = h.updater();
    updater.update(h.visual_cx, |controller, cx| {
        *controller = UpdaterController::new_with_config(store.clone(), setup.config, cx);
        controller.check_for_updates(true, cx);
    });
    h.wait_updater_status(AppUpdateStatus::Available).await;
    assert!(h.bounds("update-notification-card").is_some());

    // Create a workspace chat and mark it busy before downloading so the card offers Restart After Turn.
    let (_ws, chat) = h.create_workspace_and_chat(&workspace_dir, Some("Demo"), None, None);
    let chat_id = chat.chat_id;
    store.update(h.visual_cx, |store, cx| {
        store.update_chat_phase(&chat_id, ChatPhase::Prompting, cx);
    });

    h.park();
    h.click_no_park("update-card-download");
    h.wait_updater_status(AppUpdateStatus::Downloaded).await;

    h.click("update-card-restart-after-turn");
    assert!(updater.read_with(h.visual_cx, |c, _| c.waiting_for_idle()));
    assert!(h.bounds("update-card-cancel-wait").is_some());
    assert!(installed_archive.lock().is_none());

    // Finishing the active chat turn automatically triggers installation.
    store.update(h.visual_cx, |store, cx| {
        store.update_chat_phase(&chat_id, ChatPhase::Idle, cx);
    });
    assert!(pump_until(h.visual_cx, |_| installed_archive.lock().is_some()).await);
    assert_eq!(
        fs::read(setup.install_dir.join(mock_binary_name)).expect("read updated exe"),
        b"updated-v3-0-1-exe"
    );
}

#[gpui::test]
async fn updater_non_writable_install_dir_prompts_manual_download_and_can_dismiss_card(
    cx: &mut TestAppContext,
) {
    let (mut h, setup) = mount_updater_ui_harness(
        cx,
        "3.0.2",
        b"updated-exe",
        "missing-readonly-install",
        false,
        false,
    );
    let store = h.store();
    let overlays = h.overlays();
    let updater = h.updater();

    updater.update(h.visual_cx, |controller, cx| {
        *controller = UpdaterController::new_with_config(store.clone(), setup.config, cx);
        controller.check_for_updates(true, cx);
    });
    h.wait_updater_status(AppUpdateStatus::Available).await;
    h.click("update-card-download");

    assert_eq!(
        updater.read_with(h.visual_cx, |c, _| c.state().status),
        AppUpdateStatus::Error
    );
    assert_eq!(
        updater.read_with(h.visual_cx, |c, _| c.error_type()),
        Some(UpdateErrorType::NotWritable)
    );
    assert!(
        h.bounds("update-card-download-manually").is_some(),
        "floating card should present manual download button when install dir is not writable"
    );

    // Dismissing the floating card plays its exit transition and then unmounts while About keeps
    // the manual-update banner.
    h.click("update-card-dismiss");
    h.visual_cx
        .background_executor
        .advance_clock(OverlayMotion::TOAST_EXIT_DURATION + Duration::from_millis(20));
    h.park();
    assert!(h.bounds("update-notification-card").is_none());
    overlays.update(h.visual_cx, |overlays, cx| {
        overlays.open_settings(cx);
    });
    h.park();
    h.click("settings-nav-item:About");

    assert!(
        h.bounds("about-not-writable-banner").is_some(),
        "About page should continue showing the read-only install folder prompt"
    );
    assert!(
        h.bounds("about-download-manually").is_some(),
        "About page should provide a manual download button"
    );
    assert!(
        h.bounds("about-check-updates").is_some(),
        "About page should keep showing Check for Updates button even on not-writable error"
    );
}

#[gpui::test]
async fn settings_about_always_shows_check_updates_button_across_states(cx: &mut TestAppContext) {
    let (mut h, setup) =
        mount_updater_ui_harness(cx, "3.0.3", b"updated-v3-0-3-exe", "install", true, false);
    let workspace_dir = h.temp_dir.path().join("workspace");
    fs::create_dir_all(&workspace_dir).expect("create workspace dir");

    let store = h.store();
    let overlays = h.overlays();
    let updater = h.updater();

    updater.update(h.visual_cx, |controller, cx| {
        *controller = UpdaterController::new_with_config(store.clone(), setup.config, cx);
    });
    overlays.update(h.visual_cx, |overlays, cx| {
        overlays.open_settings(cx);
    });
    h.park();
    h.click("settings-nav-item:About");

    // Idle state shows Check for Updates.
    assert_eq!(
        updater.read_with(h.visual_cx, |c, _| c.state().status),
        AppUpdateStatus::Idle
    );
    assert!(h.bounds("about-check-updates").is_some());

    // Trigger check from Settings -> Available keeps Check for Updates visible alongside Download.
    h.click_no_park("about-check-updates");
    h.wait_updater_status(AppUpdateStatus::Available).await;
    h.park();
    assert!(h.bounds("about-check-updates").is_some());
    assert!(h.bounds("about-download-update").is_some());

    // Clicking Check for Updates while Available re-runs a check and settles cleanly.
    h.click_no_park("about-check-updates");
    h.wait_updater_status(AppUpdateStatus::Available).await;
    h.park();

    // Download update -> Downloaded (idle) keeps Check for Updates visible alongside Restart to Update.
    h.click_no_park("about-download-update");
    h.wait_updater_status(AppUpdateStatus::Downloaded).await;
    h.park();
    assert!(h.bounds("about-check-updates").is_some());
    assert!(h.bounds("about-restart-update").is_some());

    // Downloaded with a busy chat + waiting_for_idle both keep Check for Updates visible.
    let (_ws, chat) = h.create_workspace_and_chat(&workspace_dir, Some("Demo"), None, None);
    let chat_id = chat.chat_id;
    store.update(h.visual_cx, |store, cx| {
        store.update_chat_phase(&chat_id, ChatPhase::Prompting, cx);
    });

    // Trigger an About panel re-render after busy count changes.
    updater.update(h.visual_cx, |_controller, cx| {
        cx.notify();
    });
    h.park();
    assert!(h.bounds("about-check-updates").is_some());
    assert!(h.bounds("about-restart-after-turn").is_some());
    h.click("about-restart-after-turn");
    assert!(updater.read_with(h.visual_cx, |c, _| c.waiting_for_idle()));
    assert!(h.bounds("about-check-updates").is_some());

    // Cancel waiting_for_idle and finish the chat turn before switching to an error state.
    updater.update(h.visual_cx, |controller, cx| {
        controller.cancel_waiting_for_idle(cx);
    });
    store.update(h.visual_cx, |store, cx| {
        store.update_chat_phase(&chat_id, ChatPhase::Idle, cx);
    });

    // Generic error state keeps Check for Updates visible and clickable.
    setup.server_state.lock().manifest_version = None;
    updater.update(h.visual_cx, |controller, cx| {
        controller.check_for_updates(true, cx);
    });
    h.wait_updater_status(AppUpdateStatus::Error).await;
    h.park();
    assert!(h.bounds("about-check-updates").is_some());
}

#[gpui::test]
async fn onboarding_wizard_commits_harnesses_and_prewarms_models(cx: &mut TestAppContext) {
    use nmd_chat::agent_client::{BoxFuture, ClientEvent, SharedAgentClient};
    use nmd_chat::error::ChatError;
    use nmd_chat::provider_ops::{OnboardingDetectState, OnboardingHarnessCandidate};
    use nmd_chat::runtime::ClientSpawnRequest;
    use tokio::sync::mpsc;

    struct OnboardingDiscoveryFactory;

    impl AgentClientFactory for OnboardingDiscoveryFactory {
        fn spawn_client(
            &self,
            _request: ClientSpawnRequest,
        ) -> BoxFuture<
            '_,
            Result<(SharedAgentClient, mpsc::UnboundedReceiver<ClientEvent>), ChatError>,
        > {
            Box::pin(async { Err(ChatError::internal("spawn not used in onboarding test")) })
        }

        fn discover_provider_models(
            &self,
            request: ClientSpawnRequest,
        ) -> BoxFuture<'_, Result<Vec<DiscoveredProviderModel>, ChatError>> {
            Box::pin(async move {
                match request.provider.ty() {
                    ProviderType::Claude => Ok(vec![
                        DiscoveredProviderModel {
                            slug: "claude-sonnet-4".to_string(),
                            name: "Claude Sonnet 4".to_string(),
                            description: None,
                            is_default: Some(true),
                            options: None,
                        },
                        DiscoveredProviderModel {
                            slug: "claude-opus-4".to_string(),
                            name: "Claude Opus 4".to_string(),
                            description: None,
                            is_default: None,
                            options: None,
                        },
                    ]),
                    ProviderType::Acp => Ok(vec![DiscoveredProviderModel {
                        slug: "gemini-2.5-pro".to_string(),
                        name: "Gemini 2.5 Pro".to_string(),
                        description: None,
                        is_default: Some(true),
                        options: None,
                    }]),
                    ProviderType::Codex => {
                        Err(ChatError::auth_required("Codex account is not signed in."))
                    }
                    _ => Ok(Vec::new()),
                }
            })
        }
    }

    let factory: Arc<dyn AgentClientFactory> = Arc::new(OnboardingDiscoveryFactory);
    let mut h = AppTestHarness::builder()
        .with_factory(factory)
        .mount_ready(cx)
        .await;

    h.runtime.set_onboarding_candidates_override(Some(vec![
        OnboardingHarnessCandidate {
            existing_provider_id: Some(ProviderId::from("antigravity")),
            acp_preset_id: None,
            name: "Antigravity".to_string(),
            icon: "antigravity".to_string(),
            ty: ProviderType::Antigravity,
            is_builtin: true,
            detect_state: OnboardingDetectState::NotFound,
            resolved_path: None,
            version: None,
            currently_enabled: Some(true),
        },
        OnboardingHarnessCandidate {
            existing_provider_id: Some(ProviderId::from("claude")),
            acp_preset_id: None,
            name: "Claude Code".to_string(),
            icon: "claudecode".to_string(),
            ty: ProviderType::Claude,
            is_builtin: true,
            detect_state: OnboardingDetectState::Installed,
            resolved_path: Some("/usr/local/bin/claude".to_string()),
            version: Some("2.1.0".to_string()),
            currently_enabled: Some(true),
        },
        OnboardingHarnessCandidate {
            existing_provider_id: Some(ProviderId::from("codex")),
            acp_preset_id: None,
            name: "Codex".to_string(),
            icon: "codex".to_string(),
            ty: ProviderType::Codex,
            is_builtin: true,
            detect_state: OnboardingDetectState::Installed,
            resolved_path: Some("/usr/local/bin/codex".to_string()),
            version: Some("0.9.0".to_string()),
            currently_enabled: Some(true),
        },
        OnboardingHarnessCandidate {
            existing_provider_id: Some(ProviderId::from("dsh")),
            acp_preset_id: None,
            name: "DeepSeek".to_string(),
            icon: "deepseek".to_string(),
            ty: ProviderType::Dsh,
            is_builtin: true,
            detect_state: OnboardingDetectState::AvailableViaPackageRunner {
                runner: "npx".to_string(),
            },
            resolved_path: Some("/usr/local/bin/npx".to_string()),
            version: Some("0.2.2-rc.5".to_string()),
            currently_enabled: Some(true),
        },
        OnboardingHarnessCandidate {
            existing_provider_id: None,
            acp_preset_id: Some("gemini-cli"),
            name: "Gemini CLI".to_string(),
            icon: "gemini-cli".to_string(),
            ty: ProviderType::Acp,
            is_builtin: false,
            detect_state: OnboardingDetectState::Installed,
            resolved_path: Some("/usr/local/bin/gemini".to_string()),
            version: Some("0.3.1".to_string()),
            currently_enabled: None,
        },
    ]));

    let store = h.store();
    let overlays = h.overlays();
    let onboarding = h.view.update(h.visual_cx, |v, cx| v.onboarding_dialog(cx));
    assert!(store.read_with(h.visual_cx, |s, _| s.runtime_ready()));
    overlays.update(h.visual_cx, |o, cx| {
        o.open_onboarding(OnboardingMode::FirstLaunch, cx);
    });
    h.park();

    assert!(
        h.bounds("modal-card:onboarding-modal").is_some(),
        "onboarding modal should render centered card"
    );

    assert_eq!(
        onboarding.read_with(h.visual_cx, |d, _| d.current_step()),
        OnboardingStep::Appearance
    );
    assert!(!onboarding.read_with(h.visual_cx, |d, _| d.is_scanning()));

    // Verify default toggles: detected built-in & ACP presets ON; NotFound & npx-only DSH OFF.
    assert_eq!(
        onboarding.read_with(h.visual_cx, |d, _| d
            .row_enabled_for_test("existing:claude")),
        Some(true)
    );
    assert_eq!(
        onboarding.read_with(h.visual_cx, |d, _| d.row_enabled_for_test("existing:codex")),
        Some(true)
    );
    assert_eq!(
        onboarding.read_with(h.visual_cx, |d, _| d
            .row_enabled_for_test("preset:gemini-cli")),
        Some(true)
    );
    assert_eq!(
        onboarding.read_with(h.visual_cx, |d, _| d.row_enabled_for_test("existing:dsh")),
        Some(false)
    );
    assert_eq!(
        onboarding.read_with(h.visual_cx, |d, _| d
            .row_enabled_for_test("existing:antigravity")),
        Some(false)
    );

    // Step 1 -> Step 2, exercise toggle & default selection, then commit -> Step 3.
    onboarding.update(h.visual_cx, |d, cx| {
        d.advance_to_harnesses_for_test(cx);
        d.toggle_row_for_test("existing:codex", false, cx);
        d.toggle_row_for_test("existing:codex", true, cx);
        d.set_default_row_for_test("existing:claude", cx);
    });

    h.park();

    // Verify Step 2 scroll viewport does not overlap the footer buttons.
    let step2_scroll = h
        .bounds("onboarding-scroll-viewport")
        .expect("step 2 scroll viewport bounds");
    let step2_footer = h.bounds("onboarding-footer").expect("step 2 footer bounds");

    assert!(
        step2_scroll.bottom() <= step2_footer.top(),
        "Step 2 scroll viewport bottom {:?} must not overlap footer top {:?}",
        step2_scroll.bottom(),
        step2_footer.top()
    );

    onboarding.update(h.visual_cx, |d, cx| {
        d.commit_harnesses_and_advance_for_test(cx);
    });

    pump_until(h.visual_cx, |vcx| {
        let claude_ready = store.read_with(vcx, |s, app| {
            !s.provider_models(&ProviderId::from("claude")).is_empty()
                && !s.is_provider_models_refreshing(&ProviderId::from("claude"), app)
        });

        let gemini_ready = store.read_with(vcx, |s, app| {
            s.providers()
                .iter()
                .find(|p| {
                    p.ty() == ProviderType::Acp && p.options.preset.as_deref() == Some("gemini-cli")
                })
                .is_some_and(|p| {
                    !s.provider_models(&p.id).is_empty()
                        && !s.is_provider_models_refreshing(&p.id, app)
                })
        });

        let codex_settled = store.read_with(vcx, |s, app| {
            !s.is_provider_models_refreshing(&ProviderId::from("codex"), app)
        });

        claude_ready && gemini_ready && codex_settled
    })
    .await;

    // Back -> Next again must remain idempotent and not duplicate the newly created ACP provider.
    onboarding.update(h.visual_cx, |d, cx| {
        d.advance_to_harnesses_for_test(cx);
        d.commit_harnesses_and_advance_for_test(cx);
    });
    h.park();

    // Verify Step 3 shows no model pre-warming UI, keeps the Add Workspace card fully visible,
    // and never overlaps the footer even after adding a workspace.
    assert!(
        h.bounds("onboarding-model-row:claude").is_none(),
        "model pre-warming must run silently without rendering status rows in Step 3"
    );

    let step3_ws_dir = TempDir::new().expect("step3 ws dir");
    let step3_ws_id = h.add_workspace(step3_ws_dir.path(), None).id;
    h.park();

    let step3_scroll = h
        .bounds("onboarding-scroll-viewport")
        .expect("step 3 scroll viewport bounds");
    let step3_footer = h.bounds("onboarding-footer").expect("step 3 footer bounds");
    let step3_ws_card = h
        .bounds("onboarding-workspace-card")
        .expect("step 3 workspace card bounds");

    assert!(
        step3_scroll.bottom() <= step3_footer.top(),
        "Step 3 scroll viewport bottom {:?} must not overlap footer top {:?}",
        step3_scroll.bottom(),
        step3_footer.top()
    );
    assert!(
        step3_ws_card.bottom() <= step3_scroll.bottom(),
        "Step 3 workspace card bottom {:?} must fit completely inside scroll viewport bottom {:?}",
        step3_ws_card.bottom(),
        step3_scroll.bottom()
    );

    let _ = store.update(h.visual_cx, |s, cx| s.delete_workspace(&step3_ws_id, cx));
    h.park();

    let (claude_enabled, antigravity_enabled, dsh_enabled, default_id, gemini_ids, claude_models) =
        store.read_with(h.visual_cx, |s, _| {
            let gemini_ids: Vec<ProviderId> = s
                .providers()
                .iter()
                .filter(|p| {
                    p.ty() == ProviderType::Acp && p.options.preset.as_deref() == Some("gemini-cli")
                })
                .map(|p| p.id.clone())
                .collect();

            (
                s.provider_by_id(&ProviderId::from("claude"))
                    .is_some_and(|p| p.enabled),
                s.provider_by_id(&ProviderId::from("antigravity"))
                    .is_some_and(|p| p.enabled),
                s.provider_by_id(&ProviderId::from("dsh"))
                    .is_some_and(|p| p.enabled),
                s.default_provider_id().clone(),
                gemini_ids,
                s.provider_models(&ProviderId::from("claude")).to_vec(),
            )
        });

    assert!(claude_enabled);
    assert!(!antigravity_enabled);
    assert!(!dsh_enabled);
    assert_eq!(default_id, ProviderId::from("claude"));
    assert_eq!(gemini_ids.len(), 1, "gemini-cli ACP preset created once");
    assert_eq!(claude_models.len(), 2);

    let gemini_models = store.read_with(h.visual_cx, |s, _| {
        s.provider_models(&gemini_ids[0]).to_vec()
    });
    assert_eq!(gemini_models.len(), 1);
    assert_eq!(gemini_models[0].slug, "gemini-2.5-pro");

    // Verify caches were persisted to SQLite.
    let persisted_claude = h
        .runtime
        .provider_discovered_models(&ProviderId::from("claude"))
        .await;
    let persisted_gemini = h.runtime.provider_discovered_models(&gemini_ids[0]).await;
    assert_eq!(persisted_claude.len(), 2);
    assert_eq!(persisted_gemini.len(), 1);

    // Finish onboarding, create a workspace + chat, and verify composer immediately receives models.
    onboarding.update(h.visual_cx, |d, cx| {
        d.finish_for_test(cx);
    });
    h.park();
    assert!(store.read_with(h.visual_cx, |s, _| s.onboarding_completed()));
    assert!(!overlays.read_with(h.visual_cx, |o, _| o.is_onboarding_open()));

    let ws_dir = TempDir::new().expect("ws dir");
    let (ws, _chat) =
        h.create_workspace_and_chat(ws_dir.path(), None, Some(ProviderId::from("claude")), None);

    assert!(store.read_with(h.visual_cx, |s, _| {
        s.workspaces().iter().any(|w| w.id == ws.id)
    }));

    let composer = h.composer();

    let model_choices_count = composer.read_with(h.visual_cx, |c, _| {
        c.session_config_options()
            .iter()
            .find(|opt| opt.id == "model")
            .map(|opt| opt.options.len())
            .unwrap_or(0)
    });

    assert_eq!(
        model_choices_count, 2,
        "first chat should immediately expose pre-warmed models instead of a disabled picker"
    );
}

#[gpui::test]
async fn onboarding_skip_marks_completed_and_composer_tracks_refreshing(cx: &mut TestAppContext) {
    let mut h = AppTestHarness::new(cx);
    h.runtime
        .set_onboarding_candidates_override(Some(Vec::new()));

    let store = h.store();
    let overlays = h.overlays();
    let onboarding = h.view.update(h.visual_cx, |v, cx| v.onboarding_dialog(cx));

    overlays.update(h.visual_cx, |o, cx| {
        o.open_onboarding(OnboardingMode::FirstLaunch, cx);
    });
    h.park();
    onboarding.update(h.visual_cx, |d, cx| {
        d.skip_for_test(cx);
    });
    h.park();
    assert!(store.read_with(h.visual_cx, |s, _| s.onboarding_completed()));
    assert!(!overlays.read_with(h.visual_cx, |o, _| o.is_onboarding_open()));

    // Verify refreshing_model_providers propagates live into ComposerSessionState.
    let ws_dir = TempDir::new().expect("ws dir");
    let (_ws, _chat) =
        h.create_workspace_and_chat(ws_dir.path(), None, Some(ProviderId::from("claude")), None);
    store.update(h.visual_cx, |s, cx| {
        s.set_provider_models_refreshing(ProviderId::from("claude"), true, cx);
    });
    h.park();

    let composer = h.composer();
    assert!(composer.read_with(h.visual_cx, |c, _| c.is_models_refreshing_for_test()));
    store.update(h.visual_cx, |s, cx| {
        s.set_provider_models_refreshing(ProviderId::from("claude"), false, cx);
    });
    h.park();
    assert!(!composer.read_with(h.visual_cx, |c, _| c.is_models_refreshing_for_test()));
}

#[gpui::test]
async fn update_install_flushes_pending_draft_before_relaunch_hook(cx: &mut TestAppContext) {
    let workspace_dir = TempDir::new().expect("workspace dir");

    let (mut h, mut setup) = mount_updater_ui_harness(
        cx,
        "3.0.1",
        b"updated-draft-test-exe",
        "install",
        true,
        true,
    );
    h.wait_ready().await;
    fs::create_dir_all(&setup.updates_dir).expect("create updates dir");

    let store = h.store();
    let updater = h.updater();

    let (_ws, chat) = h.create_workspace_and_chat(
        workspace_dir.path(),
        Some("UpdateDraft"),
        None,
        Some("DraftTab"),
    );

    let hook_saw_draft = Arc::new(Mutex::new(None::<Option<String>>));
    let hook_capture = Arc::clone(&hook_saw_draft);
    let data_dir_for_hook = h.temp_dir.path().to_path_buf();
    let chat_id_for_hook = chat.chat_id.clone();

    setup.config.current_version = "3.0.0".to_string();

    setup.config.install_hook = Some(Arc::new(move |_archive, _target_install| {
        // Inspect SQLite on disk inside the install hook (before cx.quit()) to prove
        // the debounced draft was already flushed before relaunch starts.
        let reopened = AppRuntime::open_at(data_dir_for_hook.clone())
            .expect("open disk db inside install hook");
        let hydrated = reopened
            .hydrate_initial_state()
            .expect("hydrate inside install hook");

        let text = hydrated
            .persisted_app_state
            .drafts
            .get(&chat_id_for_hook)
            .map(|draft| draft.text.clone());
        *hook_capture.lock() = Some(text);

        Ok(())
    }));

    updater.update(h.visual_cx, |controller, cx| {
        *controller = UpdaterController::new_with_config(store.clone(), setup.config, cx);
        controller.check_for_updates(true, cx);
    });
    h.wait_updater_status(AppUpdateStatus::Available).await;

    updater.update(h.visual_cx, |controller, cx| {
        controller.download_update(cx);
    });
    h.wait_updater_status(AppUpdateStatus::Downloaded).await;

    // Type a brand-new draft and immediately trigger install_and_restart (debounce has not fired!).
    let composer = h.composer();
    composer.update_in(h.visual_cx, |composer, window, cx| {
        composer.set_draft_text("Last few characters before update", window, cx);
    });
    updater.update(h.visual_cx, |controller, cx| {
        controller.install_and_restart(cx);
    });

    assert!(
        pump_until(h.visual_cx, |_| hook_saw_draft.lock().is_some()).await,
        "install hook must execute"
    );

    assert_eq!(
        hook_saw_draft.lock().clone(),
        Some(Some("Last few characters before update".to_string())),
        "clicking Update & Restart must flush pending debounced drafts to SQLite before relaunch"
    );
}
