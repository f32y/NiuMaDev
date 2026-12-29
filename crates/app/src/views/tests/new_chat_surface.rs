use std::fs;
use std::sync::Arc;

use gpui::TestAppContext;
use nmd_base::id::ProviderId;
use nmd_chat::agent_client::ClientCapabilities;
use nmd_protocol::chat::{ChatConfigOption, ChatPhase, ConfigSelectOption};
use nmd_protocol::provider::DiscoveredProviderModel;
use parking_lot::Mutex;

use super::super::test_support::{AppTestHarness, wait_until};
use super::helpers::{RecordingClientSpec, recording_option_client_factory};
use crate::app_state::ActiveSurface;
use crate::shortcuts::{CloseTab, NewChat};
use crate::views::composer_view::ComposerEvent;

#[gpui::test]
async fn new_chat_shortcut_opens_surface_without_creating_tab_and_submits_into_selected_workspace(
    cx: &mut TestAppContext,
) {
    let call_log = Arc::new(Mutex::new(Vec::new()));

    let initial_options = vec![
        ChatConfigOption::select(
            "mode",
            "Mode",
            "auto",
            vec![
                ConfigSelectOption::new("auto", "Auto"),
                ConfigSelectOption::new("plan", "Plan"),
            ],
        ),
        ChatConfigOption::select(
            "model",
            "Model",
            "claude-sonnet-4",
            vec![
                ConfigSelectOption::new("claude-sonnet-4", "Claude Sonnet 4"),
                ConfigSelectOption::new("claude-opus-4", "Claude Opus 4"),
            ],
        ),
    ];

    let factory = recording_option_client_factory(RecordingClientSpec {
        external_chat_id: "ext-new-chat-surface-1",
        capabilities: ClientCapabilities {
            supports_images: true,
            ..ClientCapabilities::default()
        },
        initial_options,
        call_log: Arc::clone(&call_log),
        reply_text: "Created in Beta workspace",
        emit_config_updates: false,
        reject_non_start_open: true,
        turn_release: None,
    });

    let mut h = AppTestHarness::builder().with_factory(factory).mount(cx);
    h.wait_ready().await;

    let alpha_dir = h.temp_dir.path().join("alpha-ws");
    let beta_dir = h.temp_dir.path().join("beta-ws");
    fs::create_dir_all(&alpha_dir).expect("create alpha dir");
    fs::create_dir_all(&beta_dir).expect("create beta dir");

    let store = h.store();
    let ws_alpha = h.add_workspace(&alpha_dir, Some("Alpha"));
    let ws_beta = h.add_workspace(&beta_dir, Some("Beta"));

    store.update(h.visual_cx, |s, cx| {
        s.set_provider_discovered_models(
            ProviderId::from("claude"),
            vec![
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
            ],
            cx,
        );

        s.select_workspace(&ws_alpha.id, cx);
    });

    h.park();

    // Trigger NewChat shortcut (Cmd/Ctrl+N): opens NewChat surface without creating any chat tab.
    h.visual_cx.update(|window, cx| {
        window.dispatch_action(Box::new(NewChat), cx);
    });
    h.park();

    assert_eq!(
        store.read_with(h.visual_cx, |s, _| s.active_surface()),
        ActiveSurface::NewChat
    );
    assert!(
        store.read_with(h.visual_cx, |s, _| s.chats().is_empty()),
        "entering NewChat surface must not create an empty tab"
    );

    let new_chat_view = h
        .view
        .read_with(h.visual_cx, |mv, _| mv.new_chat_view().clone());
    let new_chat_composer = new_chat_view.read_with(h.visual_cx, |v, _| v.composer_view().clone());

    assert_eq!(
        new_chat_view.read_with(h.visual_cx, |v, _| v.selected_workspace_id().cloned()),
        Some(ws_alpha.id.clone())
    );
    assert_eq!(
        new_chat_composer.read_with(h.visual_cx, |c, _| c.workspace_picker_count_for_test()),
        2
    );

    let is_focused = h.visual_cx.update(|window, cx| {
        new_chat_composer
            .read(cx)
            .input_focus_handle(cx)
            .is_focused(window)
    });

    assert!(
        is_focused,
        "NewChat shortcut should focus the NewChat composer"
    );

    // Open and dismiss workspace dropdown cleanly.
    h.visual_cx.update(|window, cx| {
        new_chat_composer.update(cx, |c, cx| c.open_workspace_dropdown_for_test(window, cx));
    });
    h.park();
    assert!(
        new_chat_composer.read_with(h.visual_cx, |c, _| c.is_workspace_dropdown_open_for_test())
    );

    h.visual_cx.update(|window, cx| {
        new_chat_composer.update(cx, |c, cx| {
            assert!(c.dismiss_transient_ui(Some(window), cx));
        });
    });

    h.park();
    assert!(
        !new_chat_composer.read_with(h.visual_cx, |c, _| c.is_workspace_dropdown_open_for_test())
    );

    // Switch target workspace to Beta and select pre-start mode & model options.
    new_chat_view.update(h.visual_cx, |v, cx| {
        v.select_workspace_for_test(ws_beta.id.clone(), cx);
    });
    h.park();
    assert_eq!(
        new_chat_view.read_with(h.visual_cx, |v, _| v.selected_workspace_id().cloned()),
        Some(ws_beta.id.clone())
    );

    new_chat_composer.update(h.visual_cx, |_c, cx| {
        cx.emit(ComposerEvent::SetMode("plan".to_string()));
        cx.emit(ComposerEvent::SetConfigOption {
            config_id: "model".to_string(),
            value: "claude-opus-4".to_string(),
        });
    });

    h.park();

    // Type prompt and submit from the NewChat composer.
    h.visual_cx.update(|window, cx| {
        new_chat_composer.update(cx, |c, cx| {
            c.set_draft_text("Hello in Beta", window, cx);
            c.submit_current(window, cx);
        });
    });

    h.park();

    // Submitting switches back to Workspace and creates a chat tab under Beta.
    assert_eq!(
        store.read_with(h.visual_cx, |s, _| s.active_surface()),
        ActiveSurface::Workspace
    );

    let chats = store.read_with(h.visual_cx, |s, _| s.chats().to_vec());
    assert_eq!(chats.len(), 1);
    assert_eq!(chats[0].workspace_id, ws_beta.id);
    assert_eq!(
        store.read_with(h.visual_cx, |s, _| s.active_chat_id().cloned()),
        Some(chats[0].chat_id.clone())
    );

    assert!(
        new_chat_composer
            .read_with(h.visual_cx, |c, cx| c.draft_text(cx))
            .is_empty(),
        "NewChat composer draft should be cleared after submit"
    );

    assert!(
        wait_until(h.visual_cx, 120, 10, |_| {
            let log = call_log.lock();
            log.iter().any(|entry| entry == "send_prompt:Hello in Beta")
        })
        .await,
        "prompt should reach the agent runtime"
    );

    let log = call_log.lock().clone();
    assert!(
        log.iter().any(|entry| entry == "set_mode:plan"),
        "queued pre-start mode should transfer to new chat, got: {log:?}"
    );
    assert!(
        log.iter()
            .any(|entry| entry == "set_config:model=claude-opus-4"),
        "queued pre-start model should transfer to new chat, got: {log:?}"
    );
}

#[gpui::test]
async fn new_chat_surface_blocks_submit_without_workspace_and_preserves_surface_on_add_workspace(
    cx: &mut TestAppContext,
) {
    let mut h = AppTestHarness::builder().mount(cx);
    h.wait_ready().await;

    let store = h.store();

    // Open NewChat when no workspace exists.
    h.visual_cx.update(|window, cx| {
        window.dispatch_action(Box::new(NewChat), cx);
    });
    h.park();

    let new_chat_view = h
        .view
        .read_with(h.visual_cx, |mv, _| mv.new_chat_view().clone());
    let new_chat_composer = new_chat_view.read_with(h.visual_cx, |v, _| v.composer_view().clone());

    assert_eq!(
        store.read_with(h.visual_cx, |s, _| s.active_surface()),
        ActiveSurface::NewChat
    );
    assert_eq!(
        new_chat_view.read_with(h.visual_cx, |v, _| v.selected_workspace_id().cloned()),
        None
    );

    // Attempting to submit without a workspace must keep the draft and create no chat.
    h.visual_cx.update(|window, cx| {
        new_chat_composer.update(cx, |c, cx| {
            c.set_draft_text("Draft before workspace", window, cx);
            c.submit_current(window, cx);
        });
    });

    h.park();

    assert_eq!(
        store.read_with(h.visual_cx, |s, _| s.active_surface()),
        ActiveSurface::NewChat
    );
    assert!(store.read_with(h.visual_cx, |s, _| s.chats().is_empty()));
    assert_eq!(
        new_chat_composer.read_with(h.visual_cx, |c, cx| c.draft_text(cx)),
        "Draft before workspace"
    );

    // Adding a workspace while on NewChat keeps NewChat active, selects the new workspace,
    // and preserves the typed draft.
    let ws_dir = h.temp_dir.path().join("added-ws");
    fs::create_dir_all(&ws_dir).expect("create added ws dir");
    let added_ws = h.add_workspace(&ws_dir, Some("AddedWS"));
    h.park();

    assert_eq!(
        store.read_with(h.visual_cx, |s, _| s.active_surface()),
        ActiveSurface::NewChat
    );
    assert_eq!(
        new_chat_view.read_with(h.visual_cx, |v, _| v.selected_workspace_id().cloned()),
        Some(added_ws.id.clone())
    );
    assert_eq!(
        new_chat_composer.read_with(h.visual_cx, |c, cx| c.draft_text(cx)),
        "Draft before workspace"
    );

    // CloseTab on NewChat returns to Workspace surface without closing background tabs.
    h.visual_cx.update(|window, cx| {
        window.dispatch_action(Box::new(CloseTab), cx);
    });
    h.park();

    assert_eq!(
        store.read_with(h.visual_cx, |s, _| s.active_surface()),
        ActiveSurface::Workspace
    );
}

#[gpui::test]
async fn new_chat_view_skips_redraws_on_background_chat_updates(cx: &mut TestAppContext) {
    let mut h = AppTestHarness::builder().mount(cx);
    h.wait_ready().await;

    let ws_dir = h.temp_dir.path().join("redraw-ws");
    fs::create_dir_all(&ws_dir).expect("create redraw ws dir");
    let ws = h.add_workspace(&ws_dir, Some("RedrawWS"));

    let store = h.store();

    let bg_chat = store
        .update(h.visual_cx, |s, cx| {
            s.create_chat(Some(ws.id.clone()), None, None, cx)
        })
        .expect("create background chat");

    h.park();

    // Switch to NewChat and let initial paint settle.
    h.visual_cx.update(|window, cx| {
        window.dispatch_action(Box::new(NewChat), cx);
    });
    h.park();

    let new_chat_view = h
        .view
        .read_with(h.visual_cx, |mv, _| mv.new_chat_view().clone());
    let new_chat_composer = new_chat_view.read_with(h.visual_cx, |v, _| v.composer_view().clone());
    let before_renders = new_chat_view.read_with(h.visual_cx, |v, _| v.render_count());
    let before_composer_renders = new_chat_composer.read_with(h.visual_cx, |c, _| c.render_count());

    // Simulate background chat phase/timestamp updates that bump data_revision & feed_revision.
    store.update(h.visual_cx, |s, cx| {
        s.update_chat_phase(&bg_chat.chat_id, ChatPhase::Prompting, cx);
        s.sync_chat_updated_at(&bg_chat.chat_id, 123_456, cx);
    });
    h.park();

    let after_renders = new_chat_view.read_with(h.visual_cx, |v, _| v.render_count());
    let after_composer_renders = new_chat_composer.read_with(h.visual_cx, |c, _| c.render_count());
    assert_eq!(
        after_renders, before_renders,
        "unrelated background chat updates must not redraw NewChatView"
    );
    assert_eq!(
        after_composer_renders, before_composer_renders,
        "unrelated background chat updates must not redraw NewChatView composer"
    );
}
