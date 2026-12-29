use std::fs;
use std::path::Path;
use std::time::Duration;

use gpui::{TestAppContext, VisualTestContext};
use nmd_base::id::TranscriptItemId;
use nmd_chat_ui::PreparedRow;
use nmd_protocol::chat::{ChatPatch, ChatPhase, StoredComposerDraft, ViewOp};
use nmd_protocol::fixtures::{ChatSnapshotBuilder, assistant_msg_at, user_msg_at};
use nmd_protocol::provider::ProviderType;
use nmd_protocol::trust::WorkspaceTrustPrepareResult;
use nmd_ui::OverlayMotion;
use tempfile::TempDir;

use super::super::settings_dialog::SettingsSection;
use super::super::test_support::{AppTestHarness, pump_until};
use super::helpers::mock_streaming_factory;

#[gpui::test]
async fn streaming_append_text_isolates_topbar_sidebar_composer_and_status_bar(
    cx: &mut TestAppContext,
) {
    let mut h = AppTestHarness::new(cx);

    let (_, chat) = h.create_workspace_and_chat(
        Path::new("/tmp/stream-repo"),
        Some("Stream"),
        None,
        Some("Live Stream"),
    );

    let chat_view = h.active_chat_view();

    let snapshot = ChatSnapshotBuilder::new(chat.chat_id.clone())
        .revision(1)
        .phase(ChatPhase::Prompting)
        .title("Live Stream")
        .slots(|s| s.active_turn_started_at_ms = Some(1000))
        .items(vec![
            user_msg_at("u-1", 1, "Stream tokens", 1000),
            assistant_msg_at("a-1", 1, "Starting", true, 1100),
        ])
        .build();
    chat_view.update(h.visual_cx, |pane, cx| pane.apply_snapshot(snapshot, cx));
    h.park();

    let view = h.view.clone();

    let read_counts = |vcx: &mut VisualTestContext| {
        view.read_with(vcx, |v, cx| {
            let ws = v.workspace_view().read(cx);

            (
                v.topbar_render_count(cx),
                v.sidebar_render_count(cx),
                ws.composer_view().read(cx).render_count(),
                ws.status_bar().read(cx).render_count(),
                chat_view.read(cx).render_count(),
            )
        })
    };

    let (topbar_before, sidebar_before, composer_before, status_before, chat_before) =
        read_counts(h.visual_cx);

    for rev in 2..=6 {
        chat_view.update(h.visual_cx, |pane, cx| {
            pane.apply_patches_batch(
                &[ChatPatch {
                    chat_id: chat.chat_id.clone(),
                    from_revision: rev - 1,
                    to_revision: rev,
                    ops: vec![ViewOp::AppendText {
                        item_id: TranscriptItemId::from("a-1"),
                        delta: format!(" chunk-{rev}"),
                    }],
                }],
                cx,
            );
        });

        h.park();
    }

    let (topbar_after, sidebar_after, composer_after, status_after, chat_after) =
        read_counts(h.visual_cx);

    assert_eq!(
        topbar_after, topbar_before,
        "TopbarView must not redraw during append_text"
    );
    assert_eq!(
        sidebar_after, sidebar_before,
        "SidebarView must not redraw during append_text"
    );
    assert_eq!(
        composer_after, composer_before,
        "ComposerView must not redraw during append_text"
    );
    assert_eq!(
        status_after, status_before,
        "StatusBar must not redraw during append_text"
    );
    assert!(
        chat_after > chat_before,
        "ChatView should render streamed chunks"
    );
}

#[gpui::test]
async fn workspace_trust_modal_prompts_for_repo_scripts_and_persists_approval(
    cx: &mut TestAppContext,
) {
    let project_dir = TempDir::new().expect("project dir");

    fs::write(
        project_dir.path().join(".mcp.json"),
        "{\"mcpServers\":{\"local\":{\"command\":\"node\"}}}\n",
    )
    .expect("write .mcp.json");

    let mut h = AppTestHarness::builder()
        .raw()
        .with_factory(mock_streaming_factory())
        .mount_ready(cx)
        .await;
    let store = h.store();

    let (ws, _) = h.create_workspace_and_chat(
        project_dir.path(),
        Some("ScriptedRepo"),
        None,
        Some("Trust Check"),
    );

    h.submit_prompt("Hello scripted repo");
    h.wait_visible("modal-card:workspace-trust-modal").await;
    h.click_no_park("trust-approve-btn");

    // Wait for deferred prompt submission to complete its streamed turn.
    let completed = pump_until(h.visual_cx, |vcx| {
        h.view.read_with(vcx, |v, cx| {
            v.workspace_view()
                .read(cx)
                .active_chat_pane()
                .is_some_and(|chat| {
                    chat.read(cx)
                        .rows()
                        .iter()
                        .any(|row| matches!(row.as_ref(), PreparedRow::TurnFooter(_)))
                })
        })
    })
    .await;

    assert!(
        completed,
        "approving WorkspaceTrust modal must dispatch the deferred prompt and complete the turn"
    );

    let cached_trust = store.read_with(h.visual_cx, |store, _| {
        store.repo_script_trust_for(&ws.id).cloned()
    });
    assert!(
        cached_trust.is_some(),
        "approving WorkspaceTrust modal must refresh in-memory repo script trust cache"
    );

    // Provider-level CODEX_HOME override must be honored when writing native Codex trust config.
    let custom_codex_home = h.temp_dir.path().join("custom-codex-home");

    let mut codex_provider = store
        .read_with(h.visual_cx, |store, _| store.providers().to_vec())
        .into_iter()
        .find(|p| p.ty() == ProviderType::Codex)
        .expect("builtin codex provider");

    codex_provider.options.config_dir = custom_codex_home.to_string_lossy().to_string();

    let bg = h.visual_cx.background_executor.clone();
    let prepared = h
        .runtime
        .prepare_workspace_trust(ws, codex_provider, true, &bg)
        .await;
    assert!(matches!(
        prepared,
        WorkspaceTrustPrepareResult::Trusted { .. }
    ));

    let written_codex_cfg = custom_codex_home.join("config.toml");
    assert!(
        written_codex_cfg.is_file(),
        "Codex trust config must be written inside custom provider CODEX_HOME"
    );
    let codex_cfg_raw = fs::read_to_string(&written_codex_cfg).expect("read custom codex config");
    assert!(!codex_cfg_raw.contains(r"\\?\"));
    assert!(codex_cfg_raw.contains("trust_level = \"trusted\""));
}

#[gpui::test]
async fn sidebar_workspace_context_menu_rename_settings_history_and_bulk_actions(
    cx: &mut TestAppContext,
) {
    let mut h = AppTestHarness::new(cx);
    let store = h.store();
    let overlays = h.overlays();
    let sidebar = h.sidebar();
    let (settings_dialog, project_history) = h.view.update(h.visual_cx, |v, cx| {
        (v.settings_dialog(cx), v.project_history(cx))
    });

    let (ws, chat_a, chat_b) = store.update(h.visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/niumadev-ws-menu".to_string(),
                Some("Original Project".to_string()),
                cx,
            )
            .expect("add workspace");

        let chat_a = store
            .create_chat(Some(ws.id.clone()), None, Some("Task One".to_string()), cx)
            .expect("chat_a");
        let chat_b = store
            .create_chat(Some(ws.id.clone()), None, Some("Task Two".to_string()), cx)
            .expect("chat_b");
        store.ensure_chat_persisted(&chat_a.chat_id);
        store.ensure_chat_persisted(&chat_b.chat_id);

        (ws, chat_a, chat_b)
    });

    h.park();
    let ws_more_sel = format!("ws-more:{}", ws.id.as_str());

    // 1. Inline workspace rename via workspace context menu.
    h.click(&ws_more_sel);
    h.click("sidebar-ws-menu-rename");
    assert!(sidebar.read_with(h.visual_cx, |s, _| s.is_renaming_workspace()));
    let rename_input = sidebar.read_with(h.visual_cx, |s, _| s.rename_input().clone());

    rename_input.update_in(h.visual_cx, |input, window, cx| {
        input.set_text("Renamed Project", window, cx);
    });
    h.keystrokes("enter");
    assert_eq!(
        store.read_with(h.visual_cx, |s, _| s.workspaces()[0].name.clone()),
        "Renamed Project"
    );

    // Committing sidebar inline rename must restore focus so workspace shortcuts still work.
    let mod_prefix = h.mod_prefix();
    h.keystrokes(&format!("{mod_prefix}-f"));
    let active_chat_view = h.active_chat_view();
    assert!(
        active_chat_view.read_with(h.visual_cx, |p, _| p.is_find_open()),
        "FindInChat shortcut must still work immediately after committing sidebar inline rename"
    );
    h.keystrokes("escape");
    assert!(!active_chat_view.read_with(h.visual_cx, |p, _| p.is_find_open()));

    // 2. Project Settings deep-link opens Settings directly on Workspaces section.
    h.click(&ws_more_sel);
    h.click("sidebar-ws-menu-settings");
    assert!(overlays.read_with(h.visual_cx, |o, _| o.is_settings_open()));
    assert_eq!(
        settings_dialog.read_with(h.visual_cx, |d, _| d.section()),
        SettingsSection::Workspaces
    );

    overlays.update(h.visual_cx, |o, cx| o.dismiss_dialogs(cx));
    h.step_frame(
        (OverlayMotion::DIALOG_EXIT_DURATION + Duration::from_millis(20)).as_millis() as u64,
    );

    // 3. Hibernate All Tabs prompts confirmation when a workspace chat is busy.
    store.update(h.visual_cx, |store, cx| {
        store.update_chat_phase(&chat_a.chat_id, ChatPhase::Prompting, cx);
    });
    h.park();
    h.click(&ws_more_sel);
    h.click("sidebar-ws-menu-hibernate-all");
    h.click("confirm-ok:confirm-hibernate-workspace-chats");
    store.read_with(h.visual_cx, |store, _| {
        assert!(store.chats().iter().all(|c| c.hibernated));
    });

    // 4. Close All Tabs moves open chats out of the sidebar; Project History can reopen them.
    h.click(&ws_more_sel);
    h.click("sidebar-ws-menu-close-all");
    assert!(store.read_with(h.visual_cx, |s, _| s.chats().is_empty()));

    h.click(&ws_more_sel);
    h.click("sidebar-ws-menu-history");

    assert!(overlays.read_with(h.visual_cx, |o, _| o.is_project_history_open()));
    assert!(
        pump_until(h.visual_cx, |vcx| {
            project_history.read_with(vcx, |h, cx| h.visible_record_count(cx) == 2)
        })
        .await,
        "project history dialog should asynchronously load closed records"
    );
    assert_eq!(
        project_history.read_with(h.visual_cx, |h, cx| h.visible_record_count(cx)),
        2
    );

    project_history.update_in(h.visual_cx, |dialog, window, cx| {
        dialog.set_query_for_test("Task Two", window, cx);
    });
    h.park();
    assert_eq!(
        project_history.read_with(h.visual_cx, |h, cx| h.visible_record_count(cx)),
        1
    );

    h.click(&format!("project-history-open:{}", chat_b.chat_id.as_str()));

    assert!(
        pump_until(h.visual_cx, |vcx| {
            store.read_with(vcx, |store, _| {
                store.chats().len() == 1 && store.active_chat_id() == Some(&chat_b.chat_id)
            })
        })
        .await,
        "reopening chat from project history should complete asynchronously"
    );

    store.read_with(h.visual_cx, |store, _| {
        assert_eq!(store.chats().len(), 1);
        assert_eq!(store.active_chat_id(), Some(&chat_b.chat_id));
    });
}

#[gpui::test]
async fn delete_workspace_dialog_offers_three_horizontal_actions_and_keep_data_restores_on_readd(
    cx: &mut TestAppContext,
) {
    let mut h = AppTestHarness::new(cx);
    let store = h.store();
    let overlays = h.overlays();

    let ws_path = h
        .temp_dir
        .path()
        .join("keep-data-ws")
        .to_string_lossy()
        .into_owned();

    let (ws, chat, term) = store.update(h.visual_cx, |store, cx| {
        let ws = store
            .add_workspace(ws_path.clone(), Some("Keep Data WS".to_string()), cx)
            .expect("add workspace");

        let chat = store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Preserved Task".to_string()),
                cx,
            )
            .expect("create chat");
        store.ensure_chat_persisted(&chat.chat_id);

        store.save_chat_draft(
            &chat.chat_id,
            StoredComposerDraft {
                text: "keep this draft".to_string(),
                ..StoredComposerDraft::default()
            },
        );

        let term = store
            .create_terminal_tab(Some(ws.id.clone()), None, None, cx)
            .expect("create workspace terminal");

        (ws, chat, term)
    });

    h.park();

    // 1. Open delete workspace dialog and verify all three action buttons align horizontally.
    overlays.update(h.visual_cx, |o, cx| {
        o.confirm_delete_workspace(ws.id.clone(), ws.name.clone(), cx);
    });
    h.park();

    let with_data_bounds = h
        .bounds("confirm-ok:confirm-delete-workspace")
        .expect("Delete this workspace and its data button must render");
    let keep_data_bounds = h
        .bounds("confirm-keep-data:confirm-delete-workspace")
        .expect("Delete this workspace button must render");
    let cancel_bounds = h
        .bounds("confirm-cancel:confirm-delete-workspace")
        .expect("Cancel button must render");

    assert!(
        (f32::from(with_data_bounds.center().y) - f32::from(keep_data_bounds.center().y)).abs()
            <= 2.0
            && (f32::from(keep_data_bounds.center().y) - f32::from(cancel_bounds.center().y)).abs()
                <= 2.0,
        "three workspace delete actions must be laid out horizontally: with_data={with_data_bounds:?}, keep_data={keep_data_bounds:?}, cancel={cancel_bounds:?}"
    );

    let mut xs = [with_data_bounds, keep_data_bounds, cancel_bounds];
    xs.sort_by(|a, b| f32::from(a.origin.x).total_cmp(&f32::from(b.origin.x)));
    assert!(
        xs[0].right() <= xs[1].left() && xs[1].right() <= xs[2].left(),
        "horizontal delete dialog buttons must not overlap: {xs:?}"
    );

    // 2. Clicking Cancel keeps the workspace and its chat intact.
    h.click("confirm-cancel:confirm-delete-workspace");
    store.read_with(h.visual_cx, |s, _| {
        assert_eq!(s.workspaces().len(), 1);
        assert_eq!(s.chats().len(), 1);
    });

    // 3. Clicking "Delete this workspace" removes it from active views while preserving DB rows.
    overlays.update(h.visual_cx, |o, cx| {
        o.confirm_delete_workspace(ws.id.clone(), ws.name.clone(), cx);
    });
    h.park();
    h.click("confirm-keep-data:confirm-delete-workspace");

    store.read_with(h.visual_cx, |s, _| {
        assert!(s.workspaces().is_empty());
        assert!(s.chats().is_empty());
        assert!(s.terminals().is_empty());
        assert!(s.draft_for_chat(&chat.chat_id).is_none());
    });

    let hydrated_removed = h
        .runtime
        .rehydrate_state_for_test()
        .await
        .expect("rehydrate after keep-data remove");
    assert!(hydrated_removed.workspaces.is_empty());
    assert_eq!(hydrated_removed.removed_workspaces.len(), 1);
    assert_eq!(hydrated_removed.removed_workspaces[0].id, ws.id);
    assert!(hydrated_removed.chats.is_empty());
    assert!(hydrated_removed.terminals.is_empty());

    // 4. Re-adding the same folder restores the original workspace ID and rehydrates saved data.
    let restored_ws = store.update(h.visual_cx, |s, cx| {
        s.add_workspace(ws_path.clone(), None, cx)
            .expect("re-add previously removed workspace")
    });
    assert_eq!(
        restored_ws.id, ws.id,
        "re-adding a keep-data removed workspace must reuse its original ID"
    );

    assert!(
        pump_until(h.visual_cx, |vcx| {
            store.read_with(vcx, |s, _| {
                s.chats().iter().any(|c| c.chat_id == chat.chat_id)
                    && s.terminals().iter().any(|t| t.id == term.id)
                    && s.draft_for_chat(&chat.chat_id)
                        .is_some_and(|d| d.text == "keep this draft")
            })
        })
        .await,
        "re-adding workspace must restore preserved chats, terminals, and drafts"
    );

    // 5. Clicking "Delete this workspace and its data" permanently purges SQLite rows.
    overlays.update(h.visual_cx, |o, cx| {
        o.confirm_delete_workspace(ws.id.clone(), ws.name.clone(), cx);
    });
    h.park();
    h.click("confirm-ok:confirm-delete-workspace");

    let hydrated_deleted = h
        .runtime
        .rehydrate_state_for_test()
        .await
        .expect("rehydrate after delete with data");
    assert!(hydrated_deleted.workspaces.is_empty());
    assert!(hydrated_deleted.removed_workspaces.is_empty());
    assert!(hydrated_deleted.chats.is_empty());

    let fresh_ws = store.update(h.visual_cx, |s, cx| {
        s.add_workspace(ws_path, None, cx)
            .expect("add workspace after full delete")
    });
    assert_ne!(
        fresh_ws.id, ws.id,
        "re-adding after deleting with data must create a brand-new workspace ID"
    );
}
