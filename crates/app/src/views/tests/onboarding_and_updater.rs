use std::collections::BTreeMap;
use std::fs;
#[cfg(windows)]
use std::fs::File;
#[cfg(windows)]
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc as std_mpsc};
use std::time::{Duration, Instant};

use gpui::{TestAppContext, VisualTestContext};
use gpui_tokio::Tokio;
use nmd_base::id::{ProviderId, WorkspaceId};
use nmd_chat::runtime::AgentClientFactory;
use nmd_protocol::chat::ChatPhase;
use nmd_protocol::provider::{DiscoveredProviderModel, ProviderType};
use nmd_protocol::state::UpdateChannel;
use nmd_protocol::workspace::WorkspaceType;
use nmd_storage::preferences::AppPreferencesPatch;
use nmd_storage::records::WorkspaceConfig;
#[cfg(not(windows))]
use nmd_updater::InstallError;
#[cfg(windows)]
use nmd_updater::install_zip_package;
use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::time::sleep;
#[cfg(windows)]
use zip::ZipWriter;
#[cfg(windows)]
use zip::write::SimpleFileOptions;

use super::super::test_support::{
    click_debug, click_debug_no_park, init_test_app, mount_main_view, pump_until, wait_for_runtime,
};
#[cfg(windows)]
use crate::app_identity::{APP_WINDOWS_PACKAGE_LAYOUT, WINDOWS_EXECUTABLE_NAME};
use crate::app_runtime::{AppRuntime, now_ms};
use crate::update::{
    AppUpdateStatus, PRE_DOWNLOAD_REFRESH_MAX_AGE, UpdateErrorType, UpdaterController,
    UpdaterRuntimeConfig,
};
use crate::views::MainView;
use crate::views::onboarding_dialog::{OnboardingMode, OnboardingStep};
use crate::window::TITLEBAR_HEIGHT;

fn build_mock_update_zip(exe_bytes: &[u8]) -> Vec<u8> {
    #[cfg(windows)]
    {
        let dir = TempDir::new().expect("temp zip dir");
        let zip_path = dir.path().join("mock-release.zip");
        let file = File::create(&zip_path).expect("create zip");
        let mut writer = ZipWriter::new(file);
        writer
            .start_file(WINDOWS_EXECUTABLE_NAME, SimpleFileOptions::default())
            .expect("start zip entry");
        writer.write_all(exe_bytes).expect("write exe bytes");
        writer.finish().expect("finish zip");

        fs::read(&zip_path).expect("read zip bytes")
    }

    #[cfg(not(windows))]
    {
        exe_bytes.to_vec()
    }
}

fn spawn_mock_update_feed_server(
    version: &str,
    zip_bytes: Vec<u8>,
    cx: &mut VisualTestContext,
) -> String {
    let sha256 = hex::encode(Sha256::digest(&zip_bytes));
    let version = version.to_string();

    let (tx, rx) = std_mpsc::channel::<String>();

    cx.update(|_w, app| {
        Tokio::spawn(app, async move {
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind mock update server");
            let addr = listener.local_addr().expect("local addr");
            let base_url = format!("http://{addr}");

            let manifest = format!(
                r#"{{
                    "version": "{version}",
                    "tag": "v{version}",
                    "releaseDate": "2026-05-01T12:00:00Z",
                    "releaseNotes": "Highlights:\n- Faster startup\n- Auto-update flow",
                    "targets": {{
                        "windows-x86_64": {{
                            "url": "{base_url}/NiuMaDev-{version}.zip",
                            "sha256": "{sha256}",
                            "size": {}
                        }}
                    }}
                }}"#,
                zip_bytes.len()
            );

            let _ = tx.send(base_url);

            for _ in 0..10 {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };

                let manifest_body = manifest.clone();
                let payload = zip_bytes.clone();
                let zip_route = format!("/NiuMaDev-{version}.zip");

                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];

                    let Ok(read) = stream.read(&mut buf).await else {
                        return;
                    };

                    let req = String::from_utf8_lossy(&buf[..read]);

                    let path = req
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/");

                    if path == "/v3/stable.json" || path == "/v3/nightly.json" {
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            manifest_body.len()
                        );
                        let _ = stream.write_all(header.as_bytes()).await;
                        let _ = stream.write_all(manifest_body.as_bytes()).await;
                    } else if path == zip_route {
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/zip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            payload.len()
                        );
                        let _ = stream.write_all(header.as_bytes()).await;
                        let _ = stream.write_all(&payload).await;
                    } else {
                        let _ = stream
                            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                    }

                    let _ = stream.shutdown().await;
                });
            }
        })
        .detach();
    });

    rx.recv_timeout(Duration::from_secs(5))
        .expect("mock update server URL")
}

struct DynamicMockUpdateFeedState {
    manifest_version: Option<String>,
    releases: BTreeMap<String, Vec<u8>>,
    manifest_requests: usize,
    download_requests: Vec<String>,
}

fn spawn_dynamic_mock_update_feed_server(
    initial_version: &str,
    releases: Vec<(&str, Vec<u8>)>,
    cx: &mut VisualTestContext,
) -> (String, Arc<Mutex<DynamicMockUpdateFeedState>>) {
    let release_map = releases
        .into_iter()
        .map(|(version, bytes)| (version.to_string(), bytes))
        .collect::<BTreeMap<_, _>>();

    let state = Arc::new(Mutex::new(DynamicMockUpdateFeedState {
        manifest_version: Some(initial_version.to_string()),
        releases: release_map,
        manifest_requests: 0,
        download_requests: Vec::new(),
    }));
    let server_state = Arc::clone(&state);
    let (tx, rx) = std_mpsc::channel::<String>();

    cx.update(|_w, app| {
        Tokio::spawn(app, async move {
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind dynamic mock update server");
            let addr = listener.local_addr().expect("local addr");
            let base_url = format!("http://{addr}");

            let _ = tx.send(base_url.clone());

            for _ in 0..64 {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };

                let base_url = base_url.clone();
                let server_state = Arc::clone(&server_state);

                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];

                    let Ok(read) = stream.read(&mut buf).await else {
                        return;
                    };

                    let req = String::from_utf8_lossy(&buf[..read]);

                    let path = req
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/");

                    if path == "/v3/stable.json" || path == "/v3/nightly.json" {
                        let manifest_body = {
                            let mut guard = server_state.lock();
                            guard.manifest_requests += 1;

                            guard.manifest_version.clone().map(|version| {
                                let payload = guard
                                    .releases
                                    .get(&version)
                                    .cloned()
                                    .unwrap_or_else(|| build_mock_update_zip(b"placeholder"));
                                let sha256 = hex::encode(Sha256::digest(&payload));

                                format!(
                                    r#"{{
                                        "version": "{version}",
                                        "tag": "v{version}",
                                        "releaseDate": "2026-05-01T12:00:00Z",
                                        "releaseNotes": "Release {version}",
                                        "targets": {{
                                            "windows-x86_64": {{
                                                "url": "{base_url}/NiuMaDev-{version}.zip",
                                                "sha256": "{sha256}",
                                                "size": {}
                                            }}
                                        }}
                                    }}"#,
                                    payload.len()
                                )
                            })
                        };

                        if let Some(body) = manifest_body {
                            let header = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = stream.write_all(header.as_bytes()).await;
                            let _ = stream.write_all(body.as_bytes()).await;
                        } else {
                            let _ = stream
                                .write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                .await;
                        }
                    } else if let Some(version) = path
                        .strip_prefix("/NiuMaDev-")
                        .and_then(|rest| rest.strip_suffix(".zip"))
                    {
                        let payload = {
                            let mut guard = server_state.lock();
                            guard.download_requests.push(path.to_string());
                            guard.releases.get(version).cloned()
                        };

                        if let Some(payload) = payload {
                            let header = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/zip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                payload.len()
                            );
                            let _ = stream.write_all(header.as_bytes()).await;
                            let _ = stream.write_all(&payload).await;
                        } else {
                            let _ = stream
                                .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                .await;
                        }
                    } else {
                        let _ = stream
                            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                    }

                    let _ = stream.shutdown().await;
                });
            }
        })
        .detach();
    });

    let base_url = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("dynamic mock update server URL");

    (base_url, state)
}

#[gpui::test]
async fn settings_about_renders_actions_and_persists_update_preferences(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let data_path = temp_dir.path().to_path_buf();
    let bridge = AppRuntime::open_at(data_path.clone()).expect("open bridge");
    init_test_app(cx);

    let (view, visual_cx) = mount_main_view(bridge, cx);
    let (store, overlays) = view.read_with(visual_cx, |main_view, _| {
        (main_view.state().clone(), main_view.overlays().clone())
    });
    overlays.update(visual_cx, |overlays, cx| {
        overlays.open_settings(cx);
    });
    visual_cx.run_until_parked();
    click_debug(visual_cx, "settings-nav-item:About");

    assert!(visual_cx.debug_bounds("settings-about-panel").is_some());
    assert!(visual_cx.debug_bounds("settings-about-identity").is_some());
    assert!(visual_cx.debug_bounds("about-copy-system-info").is_none());
    assert!(visual_cx.debug_bounds("about-open-data-dir").is_none());

    overlays.update(visual_cx, |overlays, cx| {
        overlays.push_toast(nmd_ui::ToastTone::Success, "Saved", None, cx);
    });
    visual_cx.run_until_parked();

    let toast_bounds = visual_cx
        .debug_bounds("toast-viewport")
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

    store.update(visual_cx, |store, cx| {
        store.patch_preferences(
            AppPreferencesPatch {
                auto_check_updates: Some(false),
                update_channel: Some(UpdateChannel::Nightly),
                ..AppPreferencesPatch::default()
            },
            cx,
        );
    });

    visual_cx.run_until_parked();
    store
        .read_with(visual_cx, |s, _| s.runtime().clone())
        .flush_db()
        .await;

    let reopened = AppRuntime::open_at(data_path).expect("reopen bridge");
    let hydrated = reopened.hydrate_initial_state().expect("hydrate state");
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
    let temp_dir = TempDir::new().expect("temp data dir");
    let install_dir = temp_dir.path().join("install");
    let updates_dir = temp_dir.path().join("updates");
    let workspace_dir = temp_dir.path().join("workspace");
    #[cfg(windows)]
    let mock_binary_name = WINDOWS_EXECUTABLE_NAME;
    #[cfg(not(windows))]
    let mock_binary_name = "NiuMaDev";

    fs::create_dir_all(&install_dir).expect("create install dir");
    fs::create_dir_all(&workspace_dir).expect("create workspace dir");
    fs::write(install_dir.join(mock_binary_name), b"old-v3-exe").expect("seed old exe");
    let bridge = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("open bridge");
    init_test_app(cx);

    let installed_archive = Arc::new(Mutex::new(None::<PathBuf>));
    let installed_capture = Arc::clone(&installed_archive);
    let staging_dir = updates_dir.join("staging");

    let (view, visual_cx) = cx.add_window_view(|window, cx| {
        let placeholder_config = UpdaterRuntimeConfig {
            feed_base_url: "http://127.0.0.1:1".to_string(),
            current_version: "3.0.0-alpha.0".to_string(),
            target_key: "windows-x86_64".to_string(),
            updates_dir: updates_dir.clone(),
            install_dir: Some(install_dir.clone()),
            use_sparkle: false,
            auto_schedule: false,
            quit_on_install: false,
            install_hook: None,
        };

        MainView::new_with_bridge_and_updater_config(
            Instant::now(),
            bridge,
            placeholder_config,
            window,
            cx,
        )
    });
    visual_cx.run_until_parked();

    let zip_bytes = build_mock_update_zip(b"updated-v3-0-1-exe");
    let feed_base_url = spawn_mock_update_feed_server("3.0.1", zip_bytes, visual_cx);
    let (store, updater) = view.read_with(visual_cx, |main_view, _| {
        (main_view.state().clone(), main_view.updater().clone())
    });

    let real_config = UpdaterRuntimeConfig {
        feed_base_url,
        current_version: "3.0.0-alpha.0".to_string(),
        target_key: "windows-x86_64".to_string(),
        updates_dir,
        install_dir: Some(install_dir.clone()),
        use_sparkle: false,
        auto_schedule: false,
        quit_on_install: false,
        install_hook: Some(Arc::new(move |archive, target_install| {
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
        })),
    };

    updater.update(visual_cx, |controller, cx| {
        *controller = UpdaterController::new_with_config(store.clone(), real_config, cx);
        controller.check_for_updates(true, cx);
    });
    pump_until(visual_cx, |visual_cx| {
        updater.read_with(visual_cx, |c, _| c.state().status) == AppUpdateStatus::Available
    })
    .await;

    assert_eq!(
        updater.read_with(visual_cx, |c, _| c.state().status),
        AppUpdateStatus::Available
    );
    assert!(visual_cx.debug_bounds("update-notification-card").is_some());

    // Create a workspace chat and mark it busy before downloading so the card offers Restart After Turn.
    let chat_id = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(workspace_dir.display().to_string(), Some("Demo".into()), cx)
            .expect("add workspace");
        let chat = store
            .create_chat(Some(ws.id), None, None, cx)
            .expect("create chat");
        store.update_chat_phase(&chat.chat_id, ChatPhase::Prompting, cx);

        chat.chat_id
    });

    visual_cx.run_until_parked();
    click_debug_no_park(visual_cx, "update-card-download");
    pump_until(visual_cx, |visual_cx| {
        updater.read_with(visual_cx, |c, _| c.state().status) == AppUpdateStatus::Downloaded
    })
    .await;
    assert_eq!(
        updater.read_with(visual_cx, |c, _| c.state().status),
        AppUpdateStatus::Downloaded
    );

    click_debug(visual_cx, "update-card-restart-after-turn");
    assert!(updater.read_with(visual_cx, |c, _| c.waiting_for_idle()));
    assert!(visual_cx.debug_bounds("update-card-cancel-wait").is_some());
    assert!(installed_archive.lock().is_none());

    // Finishing the active chat turn automatically triggers installation.
    store.update(visual_cx, |store, cx| {
        store.update_chat_phase(&chat_id, ChatPhase::Idle, cx);
    });
    pump_until(visual_cx, |_visual_cx| installed_archive.lock().is_some()).await;
    assert!(installed_archive.lock().is_some());
    assert_eq!(
        fs::read(install_dir.join(mock_binary_name)).expect("read updated exe"),
        b"updated-v3-0-1-exe"
    );
}

#[gpui::test]
async fn updater_non_writable_install_dir_prompts_manual_download_and_can_dismiss_card(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let updates_dir = temp_dir.path().join("updates");
    let unwritable_install_dir = temp_dir.path().join("missing-readonly-install");
    let bridge = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("open bridge");
    init_test_app(cx);

    let (view, visual_cx) = cx.add_window_view(|window, cx| {
        let placeholder_config = UpdaterRuntimeConfig {
            feed_base_url: "http://127.0.0.1:1".to_string(),
            current_version: "3.0.0-alpha.0".to_string(),
            target_key: "windows-x86_64".to_string(),
            updates_dir: updates_dir.clone(),
            install_dir: Some(unwritable_install_dir.clone()),
            use_sparkle: false,
            auto_schedule: false,
            quit_on_install: false,
            install_hook: None,
        };

        MainView::new_with_bridge_and_updater_config(
            Instant::now(),
            bridge,
            placeholder_config,
            window,
            cx,
        )
    });
    visual_cx.run_until_parked();

    let zip_bytes = build_mock_update_zip(b"updated-exe");
    let feed_base_url = spawn_mock_update_feed_server("3.0.2", zip_bytes, visual_cx);

    let (store, overlays, updater) = view.read_with(visual_cx, |main_view, _| {
        (
            main_view.state().clone(),
            main_view.overlays().clone(),
            main_view.updater().clone(),
        )
    });

    let config = UpdaterRuntimeConfig {
        feed_base_url,
        current_version: "3.0.0-alpha.0".to_string(),
        target_key: "windows-x86_64".to_string(),
        updates_dir,
        install_dir: Some(unwritable_install_dir),
        use_sparkle: false,
        auto_schedule: false,
        quit_on_install: false,
        install_hook: None,
    };

    updater.update(visual_cx, |controller, cx| {
        *controller = UpdaterController::new_with_config(store.clone(), config, cx);
        controller.check_for_updates(true, cx);
    });
    pump_until(visual_cx, |visual_cx| {
        updater.read_with(visual_cx, |c, _| c.state().status) == AppUpdateStatus::Available
    })
    .await;
    click_debug(visual_cx, "update-card-download");

    assert_eq!(
        updater.read_with(visual_cx, |c, _| c.state().status),
        AppUpdateStatus::Error
    );
    assert_eq!(
        updater.read_with(visual_cx, |c, _| c.error_type()),
        Some(UpdateErrorType::NotWritable)
    );
    assert!(
        visual_cx
            .debug_bounds("update-card-download-manually")
            .is_some(),
        "floating card should present manual download button when install dir is not writable"
    );

    // Dismissing the floating card hides the overlay while About still displays the manual-update banner.
    click_debug(visual_cx, "update-card-dismiss");
    assert!(visual_cx.debug_bounds("update-notification-card").is_none());
    overlays.update(visual_cx, |overlays, cx| {
        overlays.open_settings(cx);
    });
    visual_cx.run_until_parked();
    click_debug(visual_cx, "settings-nav-item:About");

    assert!(
        visual_cx
            .debug_bounds("about-not-writable-banner")
            .is_some(),
        "About page should continue showing the read-only install folder prompt"
    );
    assert!(
        visual_cx.debug_bounds("about-download-manually").is_some(),
        "About page should provide a manual download button"
    );
    assert!(
        visual_cx.debug_bounds("about-check-updates").is_some(),
        "About page should keep showing Check for Updates button even on not-writable error"
    );
}

#[gpui::test]
async fn settings_about_always_shows_check_updates_button_across_states(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let install_dir = temp_dir.path().join("install");
    let updates_dir = temp_dir.path().join("updates");
    let workspace_dir = temp_dir.path().join("workspace");
    fs::create_dir_all(&install_dir).expect("create install dir");
    fs::create_dir_all(&workspace_dir).expect("create workspace dir");
    let bridge = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("open bridge");
    init_test_app(cx);

    let (view, visual_cx) = cx.add_window_view(|window, cx| {
        let placeholder_config = UpdaterRuntimeConfig {
            feed_base_url: "http://127.0.0.1:1".to_string(),
            current_version: "3.0.0-alpha.0".to_string(),
            target_key: "windows-x86_64".to_string(),
            updates_dir: updates_dir.clone(),
            install_dir: Some(install_dir.clone()),
            use_sparkle: false,
            auto_schedule: false,
            quit_on_install: false,
            install_hook: None,
        };

        MainView::new_with_bridge_and_updater_config(
            Instant::now(),
            bridge,
            placeholder_config,
            window,
            cx,
        )
    });
    visual_cx.run_until_parked();

    let zip_bytes = build_mock_update_zip(b"updated-v3-0-3-exe");
    let feed_base_url = spawn_mock_update_feed_server("3.0.3", zip_bytes, visual_cx);

    let (store, overlays, updater) = view.read_with(visual_cx, |main_view, _| {
        (
            main_view.state().clone(),
            main_view.overlays().clone(),
            main_view.updater().clone(),
        )
    });

    let config = UpdaterRuntimeConfig {
        feed_base_url,
        current_version: "3.0.0-alpha.0".to_string(),
        target_key: "windows-x86_64".to_string(),
        updates_dir: updates_dir.clone(),
        install_dir: Some(install_dir.clone()),
        use_sparkle: false,
        auto_schedule: false,
        quit_on_install: false,
        install_hook: None,
    };

    updater.update(visual_cx, |controller, cx| {
        *controller = UpdaterController::new_with_config(store.clone(), config, cx);
    });
    overlays.update(visual_cx, |overlays, cx| {
        overlays.open_settings(cx);
    });
    visual_cx.run_until_parked();
    click_debug(visual_cx, "settings-nav-item:About");

    // Idle state shows Check for Updates.
    assert_eq!(
        updater.read_with(visual_cx, |c, _| c.state().status),
        AppUpdateStatus::Idle
    );
    assert!(visual_cx.debug_bounds("about-check-updates").is_some());

    // Trigger check from Settings -> Available keeps Check for Updates visible alongside Download.
    click_debug_no_park(visual_cx, "about-check-updates");
    pump_until(visual_cx, |visual_cx| {
        updater.read_with(visual_cx, |c, _| c.state().status) == AppUpdateStatus::Available
    })
    .await;
    visual_cx.run_until_parked();
    assert!(visual_cx.debug_bounds("about-check-updates").is_some());
    assert!(visual_cx.debug_bounds("about-download-update").is_some());

    // Clicking Check for Updates while Available re-runs a check and settles cleanly.
    click_debug_no_park(visual_cx, "about-check-updates");
    pump_until(visual_cx, |visual_cx| {
        updater.read_with(visual_cx, |c, _| c.state().status) == AppUpdateStatus::Available
    })
    .await;
    visual_cx.run_until_parked();

    // Download update -> Downloaded (idle) keeps Check for Updates visible alongside Restart to Update.
    click_debug_no_park(visual_cx, "about-download-update");
    pump_until(visual_cx, |visual_cx| {
        updater.read_with(visual_cx, |c, _| c.state().status) == AppUpdateStatus::Downloaded
    })
    .await;
    visual_cx.run_until_parked();
    assert!(visual_cx.debug_bounds("about-check-updates").is_some());
    assert!(visual_cx.debug_bounds("about-restart-update").is_some());

    // Downloaded with a busy chat + waiting_for_idle both keep Check for Updates visible.
    let chat_id = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(workspace_dir.display().to_string(), Some("Demo".into()), cx)
            .expect("add workspace");
        let chat = store
            .create_chat(Some(ws.id), None, None, cx)
            .expect("create chat");
        store.update_chat_phase(&chat.chat_id, ChatPhase::Prompting, cx);

        chat.chat_id
    });

    // Trigger an About panel re-render after busy count changes.
    updater.update(visual_cx, |_controller, cx| {
        cx.notify();
    });
    visual_cx.run_until_parked();
    assert!(visual_cx.debug_bounds("about-check-updates").is_some());
    assert!(visual_cx.debug_bounds("about-restart-after-turn").is_some());
    click_debug(visual_cx, "about-restart-after-turn");
    assert!(updater.read_with(visual_cx, |c, _| c.waiting_for_idle()));
    assert!(visual_cx.debug_bounds("about-check-updates").is_some());

    // Cancel waiting_for_idle and finish the chat turn before switching to an error state.
    updater.update(visual_cx, |controller, cx| {
        controller.cancel_waiting_for_idle(cx);
    });
    store.update(visual_cx, |store, cx| {
        store.update_chat_phase(&chat_id, ChatPhase::Idle, cx);
    });

    // Generic error state keeps Check for Updates visible and clickable.
    let failing_config = UpdaterRuntimeConfig {
        feed_base_url: "http://127.0.0.1:1".to_string(),
        current_version: "3.0.0-alpha.0".to_string(),
        target_key: "windows-x86_64".to_string(),
        updates_dir,
        install_dir: Some(install_dir),
        use_sparkle: false,
        auto_schedule: false,
        quit_on_install: false,
        install_hook: None,
    };

    updater.update(visual_cx, |controller, cx| {
        *controller = UpdaterController::new_with_config(store.clone(), failing_config, cx);
        controller.check_for_updates(true, cx);
    });
    pump_until(visual_cx, |visual_cx| {
        updater.read_with(visual_cx, |c, _| c.state().status) == AppUpdateStatus::Error
    })
    .await;
    visual_cx.run_until_parked();
    assert!(visual_cx.debug_bounds("about-check-updates").is_some());
}

#[gpui::test]
async fn updater_silent_background_refresh_updates_available_and_downloaded_states(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let install_dir = temp_dir.path().join("install");
    let updates_dir = temp_dir.path().join("updates");
    let workspace_dir = temp_dir.path().join("workspace");
    fs::create_dir_all(&install_dir).expect("create install dir");
    fs::create_dir_all(&workspace_dir).expect("create workspace dir");
    let bridge = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("open bridge");
    init_test_app(cx);

    let (view, visual_cx) = cx.add_window_view(|window, cx| {
        let placeholder_config = UpdaterRuntimeConfig {
            feed_base_url: "http://127.0.0.1:1".to_string(),
            current_version: "3.0.0-alpha.0".to_string(),
            target_key: "windows-x86_64".to_string(),
            updates_dir: updates_dir.clone(),
            install_dir: Some(install_dir.clone()),
            use_sparkle: false,
            auto_schedule: false,
            quit_on_install: false,
            install_hook: None,
        };

        MainView::new_with_bridge_and_updater_config(
            Instant::now(),
            bridge,
            placeholder_config,
            window,
            cx,
        )
    });
    visual_cx.run_until_parked();

    let (feed_base_url, server_state) = spawn_dynamic_mock_update_feed_server(
        "3.0.1",
        vec![
            ("3.0.1", build_mock_update_zip(b"exe-3-0-1")),
            ("3.0.2", build_mock_update_zip(b"exe-3-0-2")),
            ("3.0.3", build_mock_update_zip(b"exe-3-0-3")),
        ],
        visual_cx,
    );

    let (store, updater) = view.read_with(visual_cx, |main_view, _| {
        (main_view.state().clone(), main_view.updater().clone())
    });

    let config = UpdaterRuntimeConfig {
        feed_base_url,
        current_version: "3.0.0-alpha.0".to_string(),
        target_key: "windows-x86_64".to_string(),
        updates_dir,
        install_dir: Some(install_dir),
        use_sparkle: false,
        auto_schedule: false,
        quit_on_install: false,
        install_hook: None,
    };

    updater.update(visual_cx, |controller, cx| {
        *controller = UpdaterController::new_with_config(store.clone(), config, cx);
        controller.check_for_updates(true, cx);
    });
    pump_until(visual_cx, |visual_cx| {
        updater.read_with(visual_cx, |c, _| c.state().status) == AppUpdateStatus::Available
    })
    .await;

    assert_eq!(
        updater.read_with(visual_cx, |c, _| {
            c.state().release.as_ref().map(|r| r.version.clone())
        }),
        Some("3.0.1".to_string())
    );

    // Dismiss the 3.0.1 floating card; silent refresh failures must preserve Available state
    // without entering Error, changing checked_at_ms, or waking observers.
    updater.update(visual_cx, |controller, cx| {
        controller.dismiss_floating_card(cx);
    });
    assert!(!updater.read_with(visual_cx, |c, _| c.should_show_floating_card()));
    let checked_before_error = updater.read_with(visual_cx, |c, _| c.state().checked_at_ms);
    let notify_count = Arc::new(AtomicUsize::new(0));
    let notify_counter = Arc::clone(&notify_count);

    let _observer = visual_cx.update(|_w, cx| {
        cx.observe(&updater, move |_entity, _cx| {
            notify_counter.fetch_add(1, Ordering::SeqCst);
        })
    });

    server_state.lock().manifest_version = None;
    assert!(updater.read_with(visual_cx, |c, _| c.can_run_background_check_for_test()));

    updater.update(visual_cx, |controller, cx| {
        controller.trigger_background_check_for_test(cx);
    });
    pump_until(visual_cx, |_visual_cx| {
        server_state.lock().manifest_requests >= 2
    })
    .await;
    pump_until(visual_cx, |visual_cx| {
        updater.read_with(visual_cx, |c, _| c.can_run_background_check_for_test())
    })
    .await;

    assert_eq!(
        updater.read_with(visual_cx, |c, _| c.state().status),
        AppUpdateStatus::Available
    );
    assert_eq!(
        updater.read_with(visual_cx, |c, _| {
            c.state().release.as_ref().map(|r| r.version.clone())
        }),
        Some("3.0.1".to_string())
    );
    assert_eq!(
        updater.read_with(visual_cx, |c, _| c.state().checked_at_ms),
        checked_before_error
    );
    assert_eq!(notify_count.load(Ordering::SeqCst), 0);

    // Publishing 3.0.2 updates the cached release in-place and re-shows the floating card.
    server_state.lock().manifest_version = Some("3.0.2".to_string());
    updater.update(visual_cx, |controller, cx| {
        controller.trigger_background_check_for_test(cx);
    });

    // Silent refresh must not flash status back to Checking while the request is in flight.
    assert_eq!(
        updater.read_with(visual_cx, |c, _| c.state().status),
        AppUpdateStatus::Available
    );

    pump_until(visual_cx, |visual_cx| {
        updater.read_with(visual_cx, |c, _| {
            c.state()
                .release
                .as_ref()
                .is_some_and(|r| r.version == "3.0.2")
        })
    })
    .await;

    assert_eq!(
        updater.read_with(visual_cx, |c, _| c.state().status),
        AppUpdateStatus::Available
    );
    assert!(updater.read_with(visual_cx, |c, _| c.should_show_floating_card()));

    // A subsequent silent refresh returning the same 3.0.2 release must emit zero redraws.
    let notifies_before_noop = notify_count.load(Ordering::SeqCst);
    let requests_before_noop = server_state.lock().manifest_requests;

    updater.update(visual_cx, |controller, cx| {
        controller.trigger_background_check_for_test(cx);
    });
    pump_until(visual_cx, |_visual_cx| {
        server_state.lock().manifest_requests > requests_before_noop
    })
    .await;
    pump_until(visual_cx, |visual_cx| {
        updater.read_with(visual_cx, |c, _| c.can_run_background_check_for_test())
    })
    .await;
    assert_eq!(notify_count.load(Ordering::SeqCst), notifies_before_noop);

    // Download 3.0.2 to reach Downloaded state.
    updater.update(visual_cx, |controller, cx| {
        controller.download_update(cx);
    });
    pump_until(visual_cx, |visual_cx| {
        updater.read_with(visual_cx, |c, _| c.state().status) == AppUpdateStatus::Downloaded
    })
    .await;
    let archive_302 = updater
        .read_with(visual_cx, |c, _| c.downloaded_archive_path_for_test())
        .expect("downloaded 3.0.2 archive path");
    assert!(archive_302.is_file());

    // While waiting_for_idle is armed for a busy chat, background refresh must be suppressed.
    let chat_id = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(workspace_dir.display().to_string(), Some("Demo".into()), cx)
            .expect("add workspace");
        let chat = store
            .create_chat(Some(ws.id), None, None, cx)
            .expect("create chat");
        store.update_chat_phase(&chat.chat_id, ChatPhase::Prompting, cx);

        chat.chat_id
    });

    updater.update(visual_cx, |controller, cx| {
        controller.schedule_install_when_idle(cx);
    });
    assert!(updater.read_with(visual_cx, |c, _| c.waiting_for_idle()));
    assert!(!updater.read_with(visual_cx, |c, _| c.can_run_background_check_for_test()));

    // Once waiting_for_idle is cancelled, a newer 3.0.3 release supersedes the downloaded 3.0.2
    // package and deletes the stale archive asynchronously.
    updater.update(visual_cx, |controller, cx| {
        controller.cancel_waiting_for_idle(cx);
    });
    store.update(visual_cx, |store, cx| {
        store.update_chat_phase(&chat_id, ChatPhase::Idle, cx);
    });
    assert!(updater.read_with(visual_cx, |c, _| c.can_run_background_check_for_test()));
    server_state.lock().manifest_version = Some("3.0.3".to_string());
    updater.update(visual_cx, |controller, cx| {
        controller.trigger_background_check_for_test(cx);
    });

    pump_until(visual_cx, |visual_cx| {
        updater.read_with(visual_cx, |c, _| {
            c.state().status == AppUpdateStatus::Available
                && c.state()
                    .release
                    .as_ref()
                    .is_some_and(|r| r.version == "3.0.3")
        })
    })
    .await;

    assert!(
        updater
            .read_with(visual_cx, |c, _| c.downloaded_archive_path_for_test())
            .is_none()
    );

    pump_until(visual_cx, |_visual_cx| !archive_302.exists()).await;
    assert!(!archive_302.exists());
}

#[gpui::test]
async fn updater_download_refreshes_stale_manifest_and_skips_when_fresh(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let install_dir = temp_dir.path().join("install");
    let updates_dir = temp_dir.path().join("updates");
    fs::create_dir_all(&install_dir).expect("create install dir");
    let bridge = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("open bridge");
    init_test_app(cx);

    let (view, visual_cx) = cx.add_window_view(|window, cx| {
        let placeholder_config = UpdaterRuntimeConfig {
            feed_base_url: "http://127.0.0.1:1".to_string(),
            current_version: "3.0.0-alpha.0".to_string(),
            target_key: "windows-x86_64".to_string(),
            updates_dir: updates_dir.clone(),
            install_dir: Some(install_dir.clone()),
            use_sparkle: false,
            auto_schedule: false,
            quit_on_install: false,
            install_hook: None,
        };

        MainView::new_with_bridge_and_updater_config(
            Instant::now(),
            bridge,
            placeholder_config,
            window,
            cx,
        )
    });
    visual_cx.run_until_parked();

    let (feed_base_url, server_state) = spawn_dynamic_mock_update_feed_server(
        "3.0.1",
        vec![
            ("3.0.1", build_mock_update_zip(b"exe-3-0-1")),
            ("3.0.2", build_mock_update_zip(b"exe-3-0-2")),
        ],
        visual_cx,
    );

    let (store, updater) = view.read_with(visual_cx, |main_view, _| {
        (main_view.state().clone(), main_view.updater().clone())
    });

    let config = UpdaterRuntimeConfig {
        feed_base_url: feed_base_url.clone(),
        current_version: "3.0.0-alpha.0".to_string(),
        target_key: "windows-x86_64".to_string(),
        updates_dir: updates_dir.clone(),
        install_dir: Some(install_dir.clone()),
        use_sparkle: false,
        auto_schedule: false,
        quit_on_install: false,
        install_hook: None,
    };

    // Case 1: Fresh manifest (< 5 min) skips redundant manifest re-fetch before download.
    updater.update(visual_cx, |controller, cx| {
        *controller = UpdaterController::new_with_config(store.clone(), config.clone(), cx);
        controller.check_for_updates(true, cx);
    });
    pump_until(visual_cx, |visual_cx| {
        updater.read_with(visual_cx, |c, _| c.state().status) == AppUpdateStatus::Available
    })
    .await;

    assert_eq!(server_state.lock().manifest_requests, 1);
    server_state.lock().manifest_version = Some("3.0.2".to_string());
    updater.update(visual_cx, |controller, cx| {
        controller.download_update(cx);
    });
    pump_until(visual_cx, |visual_cx| {
        updater.read_with(visual_cx, |c, _| c.state().status) == AppUpdateStatus::Downloaded
    })
    .await;

    assert_eq!(server_state.lock().manifest_requests, 1);
    assert_eq!(
        updater.read_with(visual_cx, |c, _| {
            c.state().release.as_ref().map(|r| r.version.clone())
        }),
        Some("3.0.1".to_string())
    );
    assert_eq!(
        server_state.lock().download_requests,
        vec!["/NiuMaDev-3.0.1.zip".to_string()]
    );

    // Case 2: Stale manifest (>= 5 min) refreshes first and downloads the newer 3.0.2 directly.
    {
        let mut guard = server_state.lock();
        guard.manifest_version = Some("3.0.1".to_string());
        guard.download_requests.clear();
    }

    updater.update(visual_cx, |controller, cx| {
        *controller = UpdaterController::new_with_config(store.clone(), config, cx);
        controller.check_for_updates(true, cx);
    });
    pump_until(visual_cx, |visual_cx| {
        updater.read_with(visual_cx, |c, _| c.state().status) == AppUpdateStatus::Available
    })
    .await;
    server_state.lock().manifest_version = Some("3.0.2".to_string());

    let stale_ms = now_ms()
        .saturating_sub(u64::try_from(PRE_DOWNLOAD_REFRESH_MAX_AGE.as_millis()).unwrap_or(0))
        .saturating_sub(1_000);
    updater.update(visual_cx, |controller, cx| {
        controller.set_checked_at_ms_for_test(Some(stale_ms));
        controller.download_update(cx);
    });

    pump_until(visual_cx, |visual_cx| {
        updater.read_with(visual_cx, |c, _| c.state().status) == AppUpdateStatus::Downloaded
    })
    .await;

    assert_eq!(server_state.lock().manifest_requests, 3);
    assert_eq!(
        updater.read_with(visual_cx, |c, _| {
            c.state().release.as_ref().map(|r| r.version.clone())
        }),
        Some("3.0.2".to_string())
    );
    assert_eq!(
        server_state.lock().download_requests,
        vec!["/NiuMaDev-3.0.2.zip".to_string()]
    );
}

#[gpui::test]
async fn updater_download_precheck_falls_back_on_error_and_stops_on_retracted_release(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let install_dir = temp_dir.path().join("install");
    let updates_dir = temp_dir.path().join("updates");
    fs::create_dir_all(&install_dir).expect("create install dir");
    let bridge = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("open bridge");
    init_test_app(cx);

    let (view, visual_cx) = cx.add_window_view(|window, cx| {
        let placeholder_config = UpdaterRuntimeConfig {
            feed_base_url: "http://127.0.0.1:1".to_string(),
            current_version: "3.0.0-alpha.0".to_string(),
            target_key: "windows-x86_64".to_string(),
            updates_dir: updates_dir.clone(),
            install_dir: Some(install_dir.clone()),
            use_sparkle: false,
            auto_schedule: false,
            quit_on_install: false,
            install_hook: None,
        };

        MainView::new_with_bridge_and_updater_config(
            Instant::now(),
            bridge,
            placeholder_config,
            window,
            cx,
        )
    });
    visual_cx.run_until_parked();

    let (feed_base_url, server_state) = spawn_dynamic_mock_update_feed_server(
        "3.0.1",
        vec![("3.0.1", build_mock_update_zip(b"exe-3-0-1"))],
        visual_cx,
    );

    let (store, updater) = view.read_with(visual_cx, |main_view, _| {
        (main_view.state().clone(), main_view.updater().clone())
    });

    let config = UpdaterRuntimeConfig {
        feed_base_url,
        current_version: "3.0.0-alpha.0".to_string(),
        target_key: "windows-x86_64".to_string(),
        updates_dir,
        install_dir: Some(install_dir),
        use_sparkle: false,
        auto_schedule: false,
        quit_on_install: false,
        install_hook: None,
    };

    let stale_ms = now_ms()
        .saturating_sub(u64::try_from(PRE_DOWNLOAD_REFRESH_MAX_AGE.as_millis()).unwrap_or(0))
        .saturating_sub(1_000);

    // Case 1: Pre-download manifest check fails with HTTP 500 -> falls back to cached 3.0.1.
    updater.update(visual_cx, |controller, cx| {
        *controller = UpdaterController::new_with_config(store.clone(), config.clone(), cx);
        controller.check_for_updates(true, cx);
    });
    pump_until(visual_cx, |visual_cx| {
        updater.read_with(visual_cx, |c, _| c.state().status) == AppUpdateStatus::Available
    })
    .await;

    server_state.lock().manifest_version = None;
    updater.update(visual_cx, |controller, cx| {
        controller.set_checked_at_ms_for_test(Some(stale_ms));
        controller.download_update(cx);
    });
    pump_until(visual_cx, |visual_cx| {
        updater.read_with(visual_cx, |c, _| c.state().status) == AppUpdateStatus::Downloaded
    })
    .await;

    assert_eq!(
        updater.read_with(visual_cx, |c, _| {
            c.state().release.as_ref().map(|r| r.version.clone())
        }),
        Some("3.0.1".to_string())
    );
    assert_eq!(
        server_state.lock().download_requests,
        vec!["/NiuMaDev-3.0.1.zip".to_string()]
    );

    // Case 2: Pre-download manifest check finds feed reverted to current version (UpToDate) ->
    // aborts download and transitions cleanly to UpToDate.
    {
        let mut guard = server_state.lock();
        guard.manifest_version = Some("3.0.1".to_string());
        guard.download_requests.clear();
    }

    updater.update(visual_cx, |controller, cx| {
        *controller = UpdaterController::new_with_config(store.clone(), config, cx);
        controller.check_for_updates(true, cx);
    });
    pump_until(visual_cx, |visual_cx| {
        updater.read_with(visual_cx, |c, _| c.state().status) == AppUpdateStatus::Available
    })
    .await;

    server_state.lock().manifest_version = Some("3.0.0-alpha.0".to_string());
    updater.update(visual_cx, |controller, cx| {
        controller.set_checked_at_ms_for_test(Some(stale_ms));
        controller.download_update(cx);
    });
    pump_until(visual_cx, |visual_cx| {
        updater.read_with(visual_cx, |c, _| c.state().status) == AppUpdateStatus::UpToDate
    })
    .await;

    assert!(
        updater
            .read_with(visual_cx, |c, _| c.state().release.clone())
            .is_none()
    );
    assert!(server_state.lock().download_requests.is_empty());
}

#[gpui::test]
async fn onboarding_fresh_vs_existing_user_hydration(cx: &mut TestAppContext) {
    let fresh_dir = TempDir::new().expect("fresh temp dir");
    let fresh_bridge =
        AppRuntime::open_in_memory(fresh_dir.path()).expect("open fresh in-memory bridge");
    init_test_app(cx);
    let (fresh_view, fresh_visual_cx) = cx.add_window_view(|window, cx| {
        MainView::new_with_bridge(Instant::now(), fresh_bridge, window, cx)
    });
    fresh_visual_cx.run_until_parked();

    let fresh_store = fresh_view.read_with(fresh_visual_cx, |v, _| v.state().clone());
    assert!(!fresh_store.read_with(fresh_visual_cx, |s, _| s.onboarding_completed()));
    assert!(fresh_store.read_with(fresh_visual_cx, |s, _| {
        s.should_show_onboarding_on_startup()
    }));

    // Pre-populate a workspace before hydrating to simulate an existing user upgrading.
    let existing_dir = TempDir::new().expect("existing temp dir");
    let existing_bridge =
        AppRuntime::open_at(existing_dir.path().to_path_buf()).expect("open existing bridge");
    let ws_root = TempDir::new().expect("ws root");

    existing_bridge.upsert_workspace(&WorkspaceConfig {
        id: WorkspaceId::from("ws-legacy"),
        name: "Legacy".to_string(),
        root_path: ws_root.path().to_string_lossy().into_owned(),
        additional_dirs: Vec::new(),
        trust_policy: None,
        default_provider_id: None,
        workspace_type: WorkspaceType::Standard,
        bot_id: None,
        temporary: false,
        pinned: false,
        created_at_ms: 1,
        updated_at_ms: 1,
    });

    existing_bridge.flush_db().await;
    let existing_bridge =
        AppRuntime::open_at(existing_dir.path().to_path_buf()).expect("reopen seeded bridge");
    let (existing_view, existing_visual_cx) = cx.add_window_view(|window, cx| {
        MainView::new_with_bridge(Instant::now(), existing_bridge.clone(), window, cx)
    });
    existing_visual_cx.run_until_parked();
    let existing_store = existing_view.read_with(existing_visual_cx, |v, _| v.state().clone());
    assert!(existing_store.read_with(existing_visual_cx, |s, _| s.onboarding_completed()));
    assert!(!existing_store.read_with(existing_visual_cx, |s, _| {
        s.should_show_onboarding_on_startup()
    }));

    // Persisted desktop UI state should also reflect onboarding_completed = true.
    let hydrated_again = existing_bridge
        .rehydrate_state_for_test()
        .await
        .expect("re-hydrate legacy bridge");

    assert!(
        hydrated_again
            .persisted_app_state
            .desktop_ui
            .onboarding_completed
    );
}

#[gpui::test]
async fn onboarding_wizard_commits_harnesses_and_prewarms_models(cx: &mut TestAppContext) {
    use nmd_chat::agent_client::{BoxFuture, ClientEvent, SharedAgentClient};
    use nmd_chat::error::ChatError;
    use nmd_chat::provider_ops::{OnboardingDetectState, OnboardingHarnessCandidate};
    use nmd_chat::runtime::ClientSpawnRequest;
    use nmd_storage::provider::ProviderOptions;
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

    let temp_dir = TempDir::new().expect("temp data dir");
    let factory: Arc<dyn AgentClientFactory> = Arc::new(OnboardingDiscoveryFactory);
    let bridge = AppRuntime::open_in_memory_with_factory(temp_dir.path(), Some(factory))
        .expect("open in-memory bridge with onboarding factory");

    bridge.set_onboarding_candidates_override(Some(vec![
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

    init_test_app(cx);
    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);

    let (store, overlays, onboarding) = view.read_with(visual_cx, |v, _| {
        (
            v.state().clone(),
            v.overlays().clone(),
            v.onboarding_dialog().clone(),
        )
    });

    // Wait for async ChatRuntime boot so refresh_provider_models executes immediately.
    pump_until(visual_cx, |visual_cx| {
        store.read_with(visual_cx, |s, _| s.runtime_ready())
    })
    .await;
    assert!(store.read_with(visual_cx, |s, _| s.runtime_ready()));
    overlays.update(visual_cx, |o, cx| {
        o.open_onboarding(OnboardingMode::FirstLaunch, cx);
    });
    visual_cx.run_until_parked();

    assert!(
        visual_cx
            .debug_bounds("modal-card:onboarding-modal")
            .is_some(),
        "onboarding modal should render centered card"
    );

    assert_eq!(
        onboarding.read_with(visual_cx, |d, _| d.current_step()),
        OnboardingStep::Appearance
    );
    assert!(!onboarding.read_with(visual_cx, |d, _| d.is_scanning()));

    // Verify default toggles: detected built-in & ACP presets ON; NotFound & npx-only DSH OFF.
    assert_eq!(
        onboarding.read_with(visual_cx, |d, _| d.row_enabled_for_test("existing:claude")),
        Some(true)
    );
    assert_eq!(
        onboarding.read_with(visual_cx, |d, _| d.row_enabled_for_test("existing:codex")),
        Some(true)
    );
    assert_eq!(
        onboarding.read_with(visual_cx, |d, _| d
            .row_enabled_for_test("preset:gemini-cli")),
        Some(true)
    );
    assert_eq!(
        onboarding.read_with(visual_cx, |d, _| d.row_enabled_for_test("existing:dsh")),
        Some(false)
    );
    assert_eq!(
        onboarding.read_with(visual_cx, |d, _| d
            .row_enabled_for_test("existing:antigravity")),
        Some(false)
    );

    // Step 1 -> Step 2, exercise toggle & default selection, then commit -> Step 3.
    onboarding.update(visual_cx, |d, cx| {
        d.advance_to_harnesses_for_test(cx);
        d.toggle_row_for_test("existing:codex", false, cx);
        d.toggle_row_for_test("existing:codex", true, cx);
        d.set_default_row_for_test("existing:claude", cx);
    });

    visual_cx.run_until_parked();

    // Verify Step 2 scroll viewport does not overlap the footer buttons.
    let step2_scroll = visual_cx
        .debug_bounds("onboarding-scroll-viewport")
        .expect("step 2 scroll viewport bounds");
    let step2_footer = visual_cx
        .debug_bounds("onboarding-footer")
        .expect("step 2 footer bounds");

    assert!(
        step2_scroll.bottom() <= step2_footer.top(),
        "Step 2 scroll viewport bottom {:?} must not overlap footer top {:?}",
        step2_scroll.bottom(),
        step2_footer.top()
    );

    onboarding.update(visual_cx, |d, cx| {
        d.commit_harnesses_and_advance_for_test(cx);
    });

    for _ in 0..80 {
        visual_cx.run_until_parked();
        let claude_ready = store.read_with(visual_cx, |s, app| {
            !s.provider_models(&ProviderId::from("claude")).is_empty()
                && !s.is_provider_models_refreshing(&ProviderId::from("claude"), app)
        });

        let gemini_ready = store.read_with(visual_cx, |s, app| {
            s.providers()
                .iter()
                .find(|p| {
                    matches!(
                        &p.options,
                        ProviderOptions::Acp(opts) if opts.preset.as_deref() == Some("gemini-cli")
                    )
                })
                .is_some_and(|p| {
                    !s.provider_models(&p.id).is_empty()
                        && !s.is_provider_models_refreshing(&p.id, app)
                })
        });

        let codex_settled = store.read_with(visual_cx, |s, app| {
            !s.is_provider_models_refreshing(&ProviderId::from("codex"), app)
        });

        if claude_ready && gemini_ready && codex_settled {
            break;
        }

        let wait = visual_cx.update(|_window, cx| {
            Tokio::spawn(cx, async {
                sleep(Duration::from_millis(10)).await;
            })
        });
        let _ = wait.await;
    }

    // Back -> Next again must remain idempotent and not duplicate the newly created ACP provider.
    onboarding.update(visual_cx, |d, cx| {
        d.advance_to_harnesses_for_test(cx);
        d.commit_harnesses_and_advance_for_test(cx);
    });
    visual_cx.run_until_parked();

    // Verify Step 3 shows no model pre-warming UI, keeps the Add Workspace card fully visible,
    // and never overlaps the footer even after adding a workspace.
    assert!(
        visual_cx
            .debug_bounds("onboarding-model-row:claude")
            .is_none(),
        "model pre-warming must run silently without rendering status rows in Step 3"
    );

    let step3_ws_dir = TempDir::new().expect("step3 ws dir");

    let step3_ws_id = store.update(visual_cx, |s, cx| {
        s.add_workspace(step3_ws_dir.path().to_string_lossy().into_owned(), None, cx)
            .expect("add workspace on step 3")
            .id
    });

    visual_cx.run_until_parked();
    let step3_scroll = visual_cx
        .debug_bounds("onboarding-scroll-viewport")
        .expect("step 3 scroll viewport bounds");
    let step3_footer = visual_cx
        .debug_bounds("onboarding-footer")
        .expect("step 3 footer bounds");
    let step3_ws_card = visual_cx
        .debug_bounds("onboarding-workspace-card")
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

    let _ = store.update(visual_cx, |s, cx| s.delete_workspace(&step3_ws_id, cx));
    visual_cx.run_until_parked();

    let (claude_enabled, antigravity_enabled, dsh_enabled, default_id, gemini_ids, claude_models) =
        store.read_with(visual_cx, |s, _| {
            let gemini_ids: Vec<ProviderId> = s
                .providers()
                .iter()
                .filter(|p| {
                    matches!(
                        &p.options,
                        ProviderOptions::Acp(opts) if opts.preset.as_deref() == Some("gemini-cli")
                    )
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

    let gemini_models =
        store.read_with(visual_cx, |s, _| s.provider_models(&gemini_ids[0]).to_vec());
    assert_eq!(gemini_models.len(), 1);
    assert_eq!(gemini_models[0].slug, "gemini-2.5-pro");

    // Verify caches were persisted to SQLite.
    let persisted_claude = bridge
        .provider_discovered_models(&ProviderId::from("claude"))
        .await;
    let persisted_gemini = bridge.provider_discovered_models(&gemini_ids[0]).await;
    assert_eq!(persisted_claude.len(), 2);
    assert_eq!(persisted_gemini.len(), 1);

    // Finish onboarding, create a workspace + chat, and verify composer immediately receives models.
    onboarding.update(visual_cx, |d, cx| {
        d.finish_for_test(cx);
    });
    visual_cx.run_until_parked();
    assert!(store.read_with(visual_cx, |s, _| s.onboarding_completed()));
    assert!(!overlays.read_with(visual_cx, |o, _| o.is_onboarding_open()));
    let ws_dir = TempDir::new().expect("ws dir");

    let ws_id = store.update(visual_cx, |s, cx| {
        let ws = s
            .add_workspace(ws_dir.path().to_string_lossy().into_owned(), None, cx)
            .expect("add workspace");

        s.create_chat(
            Some(ws.id.clone()),
            Some(ProviderId::from("claude")),
            None,
            cx,
        )
        .expect("create claude chat");

        ws.id
    });

    assert!(store.read_with(visual_cx, |s, _| {
        s.workspaces().iter().any(|w| w.id == ws_id)
    }));
    visual_cx.run_until_parked();
    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    let model_choices_count = composer.read_with(visual_cx, |c, _| {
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
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");
    bridge.set_onboarding_candidates_override(Some(Vec::new()));
    init_test_app(cx);
    let (view, visual_cx) = mount_main_view(bridge, cx);

    let (store, overlays, onboarding) = view.read_with(visual_cx, |v, _| {
        (
            v.state().clone(),
            v.overlays().clone(),
            v.onboarding_dialog().clone(),
        )
    });

    overlays.update(visual_cx, |o, cx| {
        o.open_onboarding(OnboardingMode::FirstLaunch, cx);
    });
    visual_cx.run_until_parked();
    onboarding.update(visual_cx, |d, cx| {
        d.skip_for_test(cx);
    });
    visual_cx.run_until_parked();
    assert!(store.read_with(visual_cx, |s, _| s.onboarding_completed()));
    assert!(!overlays.read_with(visual_cx, |o, _| o.is_onboarding_open()));

    // Verify refreshing_model_providers propagates live into ComposerSessionState.
    let ws_dir = TempDir::new().expect("ws dir");

    store.update(visual_cx, |s, cx| {
        let ws = s
            .add_workspace(ws_dir.path().to_string_lossy().into_owned(), None, cx)
            .expect("add workspace");
        s.create_chat(Some(ws.id), Some(ProviderId::from("claude")), None, cx)
            .expect("create claude chat");
        s.set_provider_models_refreshing(ProviderId::from("claude"), true, cx);
    });

    visual_cx.run_until_parked();
    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });
    assert!(composer.read_with(visual_cx, |c, _| c.is_models_refreshing_for_test()));
    store.update(visual_cx, |s, cx| {
        s.set_provider_models_refreshing(ProviderId::from("claude"), false, cx);
    });
    visual_cx.run_until_parked();
    assert!(!composer.read_with(visual_cx, |c, _| c.is_models_refreshing_for_test()));
}

#[gpui::test]
async fn update_install_flushes_pending_draft_before_relaunch_hook(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let workspace_dir = TempDir::new().expect("workspace dir");
    let install_dir = temp_dir.path().join("install");
    let updates_dir = temp_dir.path().join("updates");
    fs::create_dir_all(&install_dir).expect("create install dir");
    fs::create_dir_all(&updates_dir).expect("create updates dir");
    let bridge = AppRuntime::open_at(temp_dir.path().to_path_buf()).expect("open disk bridge");
    init_test_app(cx);

    let (view, visual_cx) = cx.add_window_view(|window, cx| {
        let placeholder_config = UpdaterRuntimeConfig {
            feed_base_url: "http://127.0.0.1:1".to_string(),
            current_version: "3.0.0".to_string(),
            target_key: "windows-x86_64".to_string(),
            updates_dir: updates_dir.clone(),
            install_dir: Some(install_dir.clone()),
            use_sparkle: false,
            auto_schedule: false,
            quit_on_install: false,
            install_hook: None,
        };

        MainView::new_with_bridge_and_updater_config(
            Instant::now(),
            bridge.clone(),
            placeholder_config,
            window,
            cx,
        )
    });
    wait_for_runtime(&bridge, visual_cx).await;

    let archive_bytes = build_mock_update_zip(b"updated-draft-test-exe");
    let feed_base_url = spawn_mock_update_feed_server("3.0.1", archive_bytes, visual_cx);

    let store = view.read_with(visual_cx, |v, _| v.state().clone());
    let updater = view.read_with(visual_cx, |v, _| v.updater().clone());

    let chat = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                workspace_dir.path().to_string_lossy().to_string(),
                Some("UpdateDraft".to_string()),
                cx,
            )
            .expect("add workspace");

        store
            .create_chat(Some(ws.id), None, Some("DraftTab".to_string()), cx)
            .expect("create chat")
    });

    visual_cx.run_until_parked();
    let hook_saw_draft = Arc::new(Mutex::new(None::<Option<String>>));
    let hook_capture = Arc::clone(&hook_saw_draft);
    let data_dir_for_hook = temp_dir.path().to_path_buf();
    let chat_id_for_hook = chat.chat_id.clone();

    let real_config = UpdaterRuntimeConfig {
        feed_base_url,
        current_version: "3.0.0".to_string(),
        target_key: "windows-x86_64".to_string(),
        updates_dir,
        install_dir: Some(install_dir),
        use_sparkle: false,
        auto_schedule: false,
        quit_on_install: false,
        install_hook: Some(Arc::new(move |_archive, _target_install| {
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
        })),
    };

    updater.update(visual_cx, |controller, cx| {
        *controller = UpdaterController::new_with_config(store.clone(), real_config, cx);
        controller.check_for_updates(true, cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            updater.read_with(vcx, |c, _| c.state().status) == AppUpdateStatus::Available
        })
        .await,
        "update must become available"
    );

    updater.update(visual_cx, |controller, cx| {
        controller.download_update(cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            updater.read_with(vcx, |c, _| c.state().status) == AppUpdateStatus::Downloaded
        })
        .await,
        "update must finish downloading"
    );

    // Type a brand-new draft and immediately trigger install_and_restart (debounce has not fired!).
    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Last few characters before update", window, cx);
    });
    updater.update(visual_cx, |controller, cx| {
        controller.install_and_restart(cx);
    });

    assert!(
        pump_until(visual_cx, |_| hook_saw_draft.lock().is_some()).await,
        "install hook must execute"
    );

    assert_eq!(
        hook_saw_draft.lock().clone(),
        Some(Some("Last few characters before update".to_string())),
        "clicking Update & Restart must flush pending debounced drafts to SQLite before relaunch"
    );
}
