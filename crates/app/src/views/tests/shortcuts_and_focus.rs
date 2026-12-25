use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    AppContext, Focusable, Keystroke, Modifiers, OperatingSystem, TestAppContext,
    VisualTestContext, point, px,
};
use nmd_base::id::{ChatId, ProviderId, SubagentId, TranscriptItemId};
use nmd_chat::agent_client::{ClientEvent, SubagentDelta, TranscriptEvent};
use nmd_chat::test_support::simple_client_factory;
use nmd_chat_ui::MINIMAP_RESTING_MAX_BARS;
use nmd_protocol::chat::{
    AssistantMessageItem, ChatConfigOption, ChatPatch, ChatPhase, ChatSnapshot, ConfigSelectOption,
    SubagentStatus, TranscriptItem, UserMessageItem, ViewCursor, ViewOp, ViewSlots,
};
use nmd_protocol::provider::ProviderType;
use nmd_protocol::workspace::{ChatLifecycle, ChatType, WorkspaceType};
use nmd_storage::records::WorkspaceConfig;
use nmd_ui::{OverlayMotion, ThemeContrast};
use parking_lot::Mutex;
use tempfile::TempDir;

use super::super::test_support::{
    click_debug, click_debug_no_park, init_test_app, mount_main_view, mount_main_view_raw,
    pump_until,
};
use super::helpers::{ScriptedSubagentClient, ScriptedSubagentState};
use crate::app_runtime::{AppRuntime, now_ms};
use crate::app_state::AppState;
use crate::menus::build_app_menus;
use crate::shortcuts::{
    ACTION_NAV_QUICK_SEARCH, ACTION_WORKSPACE_ADD, ActiveShortcuts, apply_keybindings,
    find_shortcut_conflicts, shortcut_display_label,
};
use crate::views::composer_view::ComposerSessionState;
use crate::views::settings_dialog::SettingsSection;

#[gpui::test]
async fn quick_search_dialog_renders_centered_filters_and_selects_match(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");
    init_test_app(cx);
    let (view, visual_cx) = mount_main_view(bridge, cx);

    let (store, overlays, quick_search) = view.read_with(visual_cx, |main_view, _| {
        (
            main_view.state().clone(),
            main_view.overlays().clone(),
            main_view.quick_search().clone(),
        )
    });

    let (chat_alpha, _chat_beta) = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/search-repo".to_string(),
                Some("SearchRepo".to_string()),
                cx,
            )
            .expect("add workspace");

        let c1 = store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("Refactor Renderer".to_string()),
                cx,
            )
            .expect("create alpha chat");

        let c2 = store
            .create_chat(Some(ws.id), None, Some("Audit Storage".to_string()), cx)
            .expect("create beta chat");
        store.ensure_chat_persisted(&c1.chat_id);
        store.ensure_chat_persisted(&c2.chat_id);

        (c1, c2)
    });

    overlays.update(visual_cx, |overlays, cx| {
        overlays.open_quick_search(cx);
    });
    visual_cx.run_until_parked();

    let modal_bounds = visual_cx
        .debug_bounds("modal-card:quick-search-modal")
        .expect("quick search modal should render");
    assert!(
        f32::from(modal_bounds.size.width) >= 500.0,
        "quick search modal must render at full width, got {modal_bounds:?}"
    );
    assert!(
        f32::from(modal_bounds.origin.x) > 100.0,
        "quick search modal must be centered, got {modal_bounds:?}"
    );

    let search_task = quick_search.update_in(visual_cx, |dialog, window, cx| {
        dialog.set_query_for_test("Renderer", window, cx)
    });
    search_task.await;
    quick_search.update_in(visual_cx, |dialog, _window, cx| {
        assert_eq!(dialog.match_count(cx), 1);
        dialog.activate_selected(cx);
    });
    visual_cx.run_until_parked();

    assert_eq!(
        store.read_with(visual_cx, |store, _| store.active_chat_id().cloned()),
        Some(chat_alpha.chat_id)
    );
    assert!(!overlays.read_with(visual_cx, |overlays, _| overlays.is_quick_search_open()));
    assert!(overlays.read_with(visual_cx, |overlays, _| overlays.is_quick_search_mounted()));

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

    assert!(!overlays.read_with(visual_cx, |overlays, _| overlays.is_quick_search_mounted()));
}

#[gpui::test]
async fn quick_search_dialog_searches_transcript_content_filters_and_reopens_archived(
    cx: &mut TestAppContext,
) {
    use nmd_base::id::TranscriptItemId;
    use nmd_protocol::chat::{AssistantMessageItem, UserMessageItem};
    use nmd_storage::records::GlobalSearchScope;

    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");
    init_test_app(cx);
    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);

    let (store, overlays, quick_search) = view.read_with(visual_cx, |main_view, _| {
        (
            main_view.state().clone(),
            main_view.overlays().clone(),
            main_view.quick_search().clone(),
        )
    });

    let (_chat_open, chat_archived) = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/global-search-repo".to_string(),
                Some("NiuMaDev".to_string()),
                cx,
            )
            .expect("add workspace");

        let c_open = store
            .create_chat(
                Some(ws.id.clone()),
                None,
                Some("GPUI UI Review".to_string()),
                cx,
            )
            .expect("create open chat");

        let c_archived = store
            .create_chat(Some(ws.id), None, Some("iOS App 检查".to_string()), cx)
            .expect("create archived chat");
        store
            .archive_chat(&c_archived.chat_id, cx)
            .expect("archive second chat");

        (c_open, c_archived)
    });

    {
        let db = bridge.db_for_test();
        let archived_id = chat_archived.chat_id.clone();

        db.write(move |db| {
            db.append_transcript_items(
                &archived_id,
                0,
                &[
                    TranscriptItem::UserMessage(Box::new(UserMessageItem {
                        id: TranscriptItemId::from("u-arch-1"),
                        turn: 1,
                        text: "修复 macOS 测试编译警告".to_string(),
                        attachments: Vec::new(),
                        references: None,
                        created_at_ms: 2_001,
                    })),
                    TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
                        id: TranscriptItemId::from("a-arch-1"),
                        turn: 1,
                        text: "UniFFI 核心 + SwiftUI + TestFlight 打包脚本验证通过。".to_string(),
                        images: None,
                        async_questions: None,
                        streaming: false,
                        created_at_ms: 2_002,
                    })),
                ],
            )
        })
        .await
        .expect("seed archived transcript");
    }

    overlays.update(visual_cx, |overlays, cx| {
        overlays.open_quick_search(cx);
    });
    visual_cx.run_until_parked();

    // 1. Substring content match ("test" hits "TestFlight" inside archived chat) with highlight ranges
    let search_task = quick_search.update_in(visual_cx, |dialog, window, cx| {
        dialog.set_query_for_test("test", window, cx)
    });
    search_task.await;

    quick_search.update_in(visual_cx, |dialog, _window, cx| {
        assert_eq!(dialog.match_count(cx), 1);
        let hit = &dialog.response_for_test().conversations[0];
        assert_eq!(hit.chat_id, chat_archived.chat_id);
        assert_eq!(hit.lifecycle, ChatLifecycle::Archived);
        assert_eq!(
            hit.matched_item_id,
            Some(TranscriptItemId::from("a-arch-1"))
        );
        let snippet = hit.snippet.as_ref().expect("content snippet");
        assert!(!snippet.match_ranges.is_empty());
        assert_eq!(&snippet.text[snippet.match_ranges[0].clone()], "Test");
    });

    // 2. Two-character Chinese content query ("修复") matches the user message
    let search_task = quick_search.update_in(visual_cx, |dialog, window, cx| {
        dialog.set_query_for_test("修复", window, cx)
    });
    search_task.await;

    quick_search.update_in(visual_cx, |dialog, _window, cx| {
        assert_eq!(dialog.match_count(cx), 1);
        assert_eq!(
            dialog.response_for_test().conversations[0].matched_item_id,
            Some(TranscriptItemId::from("u-arch-1"))
        );
    });

    // 3. Filtering out archived or enabling titles_only excludes the archived content hit
    let search_task = quick_search.update_in(visual_cx, |dialog, _window, cx| {
        dialog.set_filters_for_test(true, false, false, false, cx)
    });
    search_task.await;
    assert_eq!(
        quick_search.read_with(visual_cx, |dialog, cx| dialog.match_count(cx)),
        0
    );

    let search_task = quick_search.update_in(visual_cx, |dialog, _window, cx| {
        dialog.set_filters_for_test(true, true, true, false, cx)
    });
    search_task.await;
    assert_eq!(
        quick_search.read_with(visual_cx, |dialog, cx| dialog.match_count(cx)),
        0
    );

    let search_task = quick_search.update_in(visual_cx, |dialog, _window, cx| {
        dialog.set_filters_for_test(true, true, false, false, cx)
    });
    search_task.await;
    assert_eq!(
        quick_search.read_with(visual_cx, |dialog, cx| dialog.match_count(cx)),
        1
    );

    // 4. Switching scope to Workspaces searches workspaces instead of conversations
    quick_search
        .update_in(visual_cx, |dialog, _window, cx| {
            dialog.set_scope_for_test(GlobalSearchScope::Workspaces, cx)
        })
        .await;

    let search_task = quick_search.update_in(visual_cx, |dialog, window, cx| {
        dialog.set_query_for_test("NiuMaDev", window, cx)
    });
    search_task.await;
    quick_search.read_with(visual_cx, |dialog, _| {
        assert_eq!(dialog.response_for_test().workspaces.len(), 1);
        assert!(dialog.response_for_test().conversations.is_empty());
    });

    quick_search
        .update_in(visual_cx, |dialog, _window, cx| {
            dialog.set_scope_for_test(GlobalSearchScope::Conversations, cx)
        })
        .await;

    let search_task = quick_search.update_in(visual_cx, |dialog, window, cx| {
        dialog.set_query_for_test("TestFlight", window, cx)
    });
    search_task.await;

    quick_search.update_in(visual_cx, |dialog, _window, cx| {
        assert_eq!(dialog.match_count(cx), 1);

        // Activating the archived hit reopens it and switches active chat
        dialog.activate_selected(cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            store.read_with(vcx, |store, _| store.active_chat_id().cloned())
                == Some(chat_archived.chat_id.clone())
        })
        .await,
        "activating archived search hit should reopen it and switch active chat"
    );

    assert_eq!(
        store.read_with(visual_cx, |store, _| store.active_chat_id().cloned()),
        Some(chat_archived.chat_id)
    );
    assert!(!overlays.read_with(visual_cx, |overlays, _| overlays.is_quick_search_open()));
}

#[gpui::test]
async fn find_in_chat_shortcut_opens_find_bar_and_loads_earlier_history_matches(
    cx: &mut TestAppContext,
) {
    use nmd_base::id::{ChatId, ExternalChatId, TranscriptItemId, WorkspaceId};
    use nmd_protocol::chat::{AssistantMessageItem, UserMessageItem};
    use nmd_storage::records::ChatRecord;

    use crate::shortcuts::FindInChat;

    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");
    init_test_app(cx);

    // Seed workspace, chat, and 120 transcript items before mounting MainView so the initial
    // 100-item tail window leaves seq 0..20 unloaded in SQLite.
    let ws_id = WorkspaceId::from("ws-find-chat");
    let chat_id = ChatId::from("chat-find-long");

    {
        let db = bridge.db_for_test();
        let ws_id = ws_id.clone();
        let chat_id = chat_id.clone();

        db.write(move |db| {
            db.upsert_workspace(
                &WorkspaceConfig {
                    id: ws_id.clone(),
                    name: "FindRepo".to_string(),
                    root_path: "/tmp/find-chat-repo".to_string(),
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

            db.upsert_chat(&ChatRecord {
                chat_id: chat_id.clone(),
                workspace_id: ws_id,
                provider_id: None,
                provider_type: ProviderType::Claude,
                external_chat_id: ExternalChatId::from("ext-find-long"),
                cwd: "/tmp/find-chat-repo".to_string(),
                title: "Long Find Chat".to_string(),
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
                last_model_id: None,
                last_thought_level: None,
                usage: None,
                plan: Vec::new(),
                backend_meta: Default::default(),
                created_at_ms: 1_000,
                updated_at_ms: 2_000,
                last_activity_at_ms: Some(2_000),
                archived_at_ms: None,
            })?;

            let mut items = Vec::with_capacity(120);

            for seq in 0..120u32 {
                let id = TranscriptItemId::from(format!("item-{seq}"));
                let turn = (seq / 2) + 1;

                let text = if seq == 5 {
                    "Early needle_marker_alpha inside unloaded history".to_string()
                } else if seq == 115 {
                    "Recent needle_marker_alpha inside loaded tail".to_string()
                } else {
                    format!("Regular transcript filler message #{seq}")
                };

                if seq % 2 == 0 {
                    items.push(TranscriptItem::UserMessage(Box::new(UserMessageItem {
                        id,
                        turn,
                        text,
                        attachments: Vec::new(),
                        references: None,
                        created_at_ms: 1_000 + u64::from(seq),
                    })));
                } else {
                    items.push(TranscriptItem::AssistantMessage(Box::new(
                        AssistantMessageItem {
                            id,
                            turn,
                            text,
                            images: None,
                            async_questions: None,
                            streaming: false,
                            created_at_ms: 1_000 + u64::from(seq),
                        },
                    )));
                }
            }

            db.append_transcript_items(&chat_id, 0, &items)
        })
        .await
        .expect("seed long transcript");
    }

    bridge
        .refresh_initial_hydration_for_test()
        .await
        .expect("refresh initial hydration");
    let (view, visual_cx) = mount_main_view(bridge, cx);
    let workspace_view = view.read_with(visual_cx, |mv, _| mv.workspace_view().clone());

    assert!(
        pump_until(visual_cx, |vcx| {
            workspace_view
                .read_with(vcx, |ws, _| ws.active_chat_view())
                .is_some_and(|pane| pane.read_with(vcx, |p, _| p.items().len() == 100))
        })
        .await,
        "initial 100-item transcript tail should hydrate before find-in-chat"
    );

    visual_cx.update(|window, cx| {
        window.dispatch_action(Box::new(FindInChat), cx);
    });
    visual_cx.run_until_parked();
    let pane = workspace_view
        .read_with(visual_cx, |ws, _| ws.active_chat_view())
        .expect("active chat view");
    assert!(pane.read_with(visual_cx, |pane, _| pane.is_find_open()));

    pane.update(visual_cx, |pane, cx| {
        pane.set_find_query("needle_marker_alpha", cx);
    });
    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(100));

    assert!(
        pump_until(visual_cx, |vcx| {
            pane.read_with(vcx, |pane, _| pane.find_earlier_match_count() == 1)
        })
        .await,
        "earlier unloaded SQLite match count should arrive"
    );

    // 1 match in the loaded tail + 1 earlier match reported from SQLite unloaded history.
    assert_eq!(
        pane.read_with(visual_cx, |pane, _| pane.find_match_count()),
        1
    );
    assert_eq!(
        pane.read_with(visual_cx, |pane, _| pane.find_earlier_match_count()),
        1
    );

    // Moving backwards from match 0 automatically loads the earlier page containing seq 5.
    pane.update(visual_cx, |pane, cx| {
        pane.find_prev(cx);
    });

    assert!(
        pump_until(visual_cx, |vcx| {
            pane.read_with(vcx, |pane, _| pane.find_match_count() == 2)
        })
        .await,
        "find_prev should load earlier history page containing seq 5"
    );

    assert_eq!(
        pane.read_with(visual_cx, |pane, _| pane.find_match_count()),
        2
    );
    assert_eq!(
        pane.read_with(visual_cx, |pane, _| pane.find_earlier_match_count()),
        0
    );
    assert_eq!(
        pane.read_with(visual_cx, |pane, _| pane.find_active_index()),
        Some(0)
    );
}

#[gpui::test]
async fn keyboard_shortcuts_and_localized_menus_drive_main_view_actions(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");
    init_test_app(cx);
    let (view, visual_cx) = mount_main_view(bridge, cx);
    let (store, overlays) = view.read_with(visual_cx, |main_view, _| {
        (main_view.state().clone(), main_view.overlays().clone())
    });

    let en_menu_titles: Vec<String> = visual_cx.update(|_window, cx| {
        build_app_menus(cx)
            .into_iter()
            .map(|menu| menu.name.to_string())
            .collect()
    });

    assert_eq!(
        en_menu_titles,
        vec!["NiuMaDev", "File", "Edit", "View", "Window"]
    );

    let dispatch = |visual_cx: &mut VisualTestContext, spec: &str| {
        let handled = visual_cx.update(|window, cx| {
            let keystroke =
                Keystroke::parse_with_os(spec, cx.platform_info().os).expect("parse keystroke");
            window.dispatch_keystroke(keystroke, cx)
        });

        visual_cx.run_until_parked();

        handled
    };
    assert!(dispatch(visual_cx, "secondary-k"));
    assert!(overlays.read_with(visual_cx, |o, _| o.is_quick_search_open()));

    assert!(dispatch(visual_cx, "secondary-k"));
    assert!(!overlays.read_with(visual_cx, |o, _| o.is_quick_search_open()));

    assert!(dispatch(visual_cx, "secondary-,"));
    assert!(overlays.read_with(visual_cx, |o, _| o.is_settings_open()));

    assert!(dispatch(visual_cx, "secondary-,"));
    assert!(!overlays.read_with(visual_cx, |o, _| o.is_settings_open()));

    assert!(store.read_with(visual_cx, |s, _| s.sidebar_open()));
    assert!(dispatch(visual_cx, "secondary-b"));
    assert!(!store.read_with(visual_cx, |s, _| s.sidebar_open()));
    assert!(dispatch(visual_cx, "secondary-b"));
    assert!(store.read_with(visual_cx, |s, _| s.sidebar_open()));

    // With no workspace added yet, New Chat opens Add Workspace modal.
    assert!(dispatch(visual_cx, "secondary-n"));
    assert!(overlays.read_with(visual_cx, |o, _| o.is_add_workspace_open()));
    overlays.update(visual_cx, |o, cx| o.dismiss_dialogs(cx));

    visual_cx.run_until_parked();

    // Switching locale updates menu titles cleanly.
    store.update(visual_cx, |s, cx| s.toggle_locale(cx));

    visual_cx.run_until_parked();

    let zh_menu_titles: Vec<String> = visual_cx.update(|_window, cx| {
        build_app_menus(cx)
            .into_iter()
            .map(|menu| menu.name.to_string())
            .collect()
    });

    assert_eq!(
        zh_menu_titles,
        vec!["NiuMaDev", "文件", "编辑", "视图", "窗口"]
    );

    // Applying a user override updates both live keymap dispatch and formatted UI labels.
    let mut overrides = BTreeMap::new();
    overrides.insert(
        ACTION_NAV_QUICK_SEARCH.to_string(),
        Some("mod+p".to_string()),
    );
    visual_cx.update(|_window, cx| {
        apply_keybindings(&overrides, cx);
    });

    let label = visual_cx.update(|_window, cx| shortcut_display_label(ACTION_NAV_QUICK_SEARCH, cx));
    assert!(
        matches!(label.as_deref(), Some("⌘P" | "Ctrl+P")),
        "expected formatted shortcut label for override, got {label:?}"
    );

    assert!(dispatch(visual_cx, "secondary-p"));
    assert!(overlays.read_with(visual_cx, |o, _| o.is_quick_search_open()));
}

fn build_multi_turn_snapshot(chat_id: &ChatId, turn_count: usize) -> ChatSnapshot {
    let mut items = Vec::with_capacity(turn_count * 2);

    for turn_idx in 0..turn_count {
        let turn_num = (turn_idx + 1) as u32;
        let base_ts = 1_700_000_000_000 + (turn_idx as u64) * 5_000;

        items.push(TranscriptItem::UserMessage(Box::new(UserMessageItem {
            id: TranscriptItemId::from(format!("u-{turn_num}")),
            turn: turn_num,
            text: format!(
                "Question for turn {turn_num}: explain layout bounds and scroll behavior"
            ),
            attachments: Vec::new(),
            references: None,
            created_at_ms: base_ts,
        })));

        items.push(TranscriptItem::AssistantMessage(Box::new(
            AssistantMessageItem {
                id: TranscriptItemId::from(format!("a-{turn_num}")),
                turn: turn_num,
                text: format!(
                    "Answer for turn {turn_num}.\n\n\
                     Paragraph one detailing virtual list behavior, item bounds, and frame probes.\n\n\
                     Paragraph two verifying vertical spacing so multiple turns span several screens.\n\n\
                     Paragraph three rounding out turn {turn_num} height cleanly."
                ),
                streaming: false,
                images: None,
                async_questions: None,
                created_at_ms: base_ts + 500,
            },
        )));
    }

    let total_items = items.len();

    ChatSnapshot {
        chat_id: chat_id.clone(),
        cursor: ViewCursor {
            revision: 1,
            start_index: 0,
            end_index: total_items,
            total_items,
        },
        items,
        slots: ViewSlots {
            phase: ChatPhase::Ready,
            title: "Minimap Test".to_string(),
            ..ViewSlots::default()
        },
    }
}

#[gpui::test]
async fn minimap_caps_resting_bars_expands_on_hover_and_stretches_fisheye(cx: &mut TestAppContext) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");
    init_test_app(cx);
    let (view, visual_cx) = mount_main_view(bridge, cx);

    let store = view.read_with(visual_cx, |main_view, _| main_view.state().clone());

    let chat = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/minimap-repo".to_string(),
                Some("Minimap".to_string()),
                cx,
            )
            .expect("add workspace");

        store
            .create_chat(Some(ws.id), None, Some("Minimap Chat".to_string()), cx)
            .expect("create chat")
    });

    visual_cx.run_until_parked();

    let (chat_view, minimap_view) = view.read_with(visual_cx, |v, cx| {
        let ws = v.workspace_view().read(cx);
        (
            ws.active_chat_view().expect("active chat view"),
            ws.minimap_view().clone(),
        )
    });

    chat_view.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(build_multi_turn_snapshot(&chat.chat_id, 24), cx);
    });
    visual_cx.run_until_parked();

    let minimap_bounds = visual_cx
        .debug_bounds("transcript-minimap")
        .expect("minimap rail bounds must render for >= 2 turns");
    let resting = minimap_view.read_with(visual_cx, |minimap, _| minimap.debug_snapshot());

    assert_eq!(resting.turn_count, 24);
    assert_eq!(
        resting.visible_bar_count, MINIMAP_RESTING_MAX_BARS,
        "at rest minimap must display at most 15 horizontal bars"
    );
    assert_eq!(
        resting.active_bar_count, 1,
        "strictly one horizontal bar must be highlighted at rest"
    );
    assert_eq!(resting.active_turn_index, Some(23));
    assert!(
        visual_cx
            .debug_bounds("transcript-minimap-preview")
            .is_none(),
        "preview card must stay hidden when not hovered"
    );

    // Reset ChatView render count to prove hovering & animating MinimapView causes 0 ChatView re-renders.
    chat_view.read_with(visual_cx, |pane, _| pane.reset_render_count());

    // Hover over the center of the minimap rail to trigger spring expansion + fisheye stretch.
    visual_cx.simulate_mouse_move(minimap_bounds.center(), None, Modifiers::none());
    visual_cx.run_until_parked();

    // Advance one frame and verify smooth fade-in expansion is in motion.
    visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(24));
    let scheduled = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    assert!(scheduled > 0, "hover expansion must schedule spring frames");
    visual_cx.run_until_parked();
    let mid = minimap_view.read_with(visual_cx, |minimap, _| minimap.debug_snapshot());

    assert!(
        mid.expand_progress > 0.0 && mid.expand_progress < 1.0,
        "intermediate frame must smoothly animate fade-in: expand={}",
        mid.expand_progress
    );
    assert_eq!(
        mid.active_bar_count, 1,
        "strictly one bar must remain highlighted mid-animation"
    );

    // Pump frames until spring settles.
    for _ in 0..40 {
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(16));
        let ran = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
        visual_cx.run_until_parked();

        if ran == 0 {
            break;
        }
    }

    let expanded = minimap_view.read_with(visual_cx, |minimap, _| minimap.debug_snapshot());
    assert_eq!(
        expanded.visible_bar_count, 24,
        "hovering must fade in additional bars beyond 15"
    );
    assert_eq!(
        expanded.active_bar_count, 1,
        "strictly one bar must be highlighted when expanded"
    );

    assert!(
        visual_cx
            .debug_bounds("transcript-minimap-preview")
            .is_some(),
        "hovering a bar must display the turn preview card"
    );

    // Verify dynamic fisheye stretch: hovered bar must be wider than distant resting bars.
    let hovered_bar = expanded
        .bars
        .iter()
        .find(|bar| bar.is_hovered)
        .expect("one bar must be hovered");

    let distant_bar = expanded.bars.first().expect("first bar exists");

    assert!(
        hovered_bar.width > distant_bar.width + 6.0,
        "pointed bar must stretch noticeably wider than distant bars: hovered={}, distant={}",
        hovered_bar.width,
        distant_bar.width
    );

    // Hovering and animating MinimapView must cause 0 re-renders of ChatView.
    let chat_renders_during_hover = chat_view.read_with(visual_cx, |pane, _| pane.render_count());
    assert_eq!(
        chat_renders_during_hover, 0,
        "MinimapView hover/spring frames must not re-render ChatView"
    );

    // Move cursor away and verify smooth fade-out collapse back to 15 bars.
    visual_cx.simulate_mouse_move(point(px(640.0), px(280.0)), None, Modifiers::none());
    visual_cx.run_until_parked();

    for _ in 0..40 {
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(16));
        let ran = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
        visual_cx.run_until_parked();

        if ran == 0 {
            break;
        }
    }

    let collapsed = minimap_view.read_with(visual_cx, |minimap, _| minimap.debug_snapshot());
    assert_eq!(collapsed.visible_bar_count, MINIMAP_RESTING_MAX_BARS);
    assert_eq!(collapsed.active_bar_count, 1);
    assert!(
        visual_cx
            .debug_bounds("transcript-minimap-preview")
            .is_none()
    );

    // Under reduce_motion, hovering snaps immediately to expanded bars with 0 scheduled frames.
    visual_cx.update(|_window, cx| cx.set_reduce_motion(true));
    let minimap_bounds = visual_cx
        .debug_bounds("transcript-minimap")
        .expect("minimap bounds");
    visual_cx.simulate_mouse_move(minimap_bounds.center(), None, Modifiers::none());
    visual_cx.run_until_parked();
    let snapped = minimap_view.read_with(visual_cx, |minimap, _| minimap.debug_snapshot());
    assert_eq!(snapped.visible_bar_count, 24);
    assert!((snapped.expand_progress - 1.0).abs() < 0.001);
    let frames_under_reduce_motion = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
    assert_eq!(frames_under_reduce_motion, 0);
}

#[gpui::test]
async fn minimap_tracks_exact_scroll_position_jumps_and_isolates_streaming(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");
    init_test_app(cx);
    let (view, visual_cx) = mount_main_view(bridge, cx);

    let store = view.read_with(visual_cx, |main_view, _| main_view.state().clone());

    let chat = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/minimap-scroll-repo".to_string(),
                Some("Scroll".to_string()),
                cx,
            )
            .expect("add workspace");

        store
            .create_chat(Some(ws.id), None, Some("Scroll Chat".to_string()), cx)
            .expect("create chat")
    });

    visual_cx.run_until_parked();

    let (chat_view, minimap_view) = view.read_with(visual_cx, |v, cx| {
        let ws = v.workspace_view().read(cx);
        (
            ws.active_chat_view().expect("active chat view"),
            ws.minimap_view().clone(),
        )
    });

    chat_view.update(visual_cx, |pane, cx| {
        pane.apply_snapshot(build_multi_turn_snapshot(&chat.chat_id, 16), cx);
    });
    visual_cx.run_until_parked();

    // Initially at bottom: turn 15 active, strictly 1 bar highlighted.
    let at_bottom = minimap_view.read_with(visual_cx, |minimap, _| minimap.debug_snapshot());
    assert_eq!(at_bottom.active_turn_index, Some(15));
    assert_eq!(at_bottom.active_bar_count, 1);

    // Scroll to top: turn 0 active, strictly 1 bar highlighted.
    chat_view.update(visual_cx, |pane, cx| {
        pane.scroll_to_top(cx);
    });
    visual_cx.run_until_parked();
    let at_top = minimap_view.read_with(visual_cx, |minimap, _| minimap.debug_snapshot());
    assert_eq!(at_top.active_turn_index, Some(0));
    assert_eq!(at_top.active_bar_count, 1);

    // Click the center of the minimap rail -> jumps cleanly to a middle turn and stays accurate.
    click_debug(visual_cx, "transcript-minimap");

    for _ in 0..20 {
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(16));
        let ran = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
        visual_cx.run_until_parked();

        if ran == 0 {
            break;
        }
    }

    let at_mid = minimap_view.read_with(visual_cx, |minimap, _| minimap.debug_snapshot());
    let mid_active = at_mid
        .active_turn_index
        .expect("middle jump must highlight an active turn");
    assert!(
        (6..=9).contains(&mid_active),
        "clicking center of 16-turn minimap must jump to middle turn, got {mid_active}"
    );
    assert_eq!(at_mid.active_bar_count, 1);

    // Move cursor off minimap, scroll back to bottom, and verify streaming append_text causes
    // 0 MinimapView re-renders.
    visual_cx.simulate_mouse_move(point(px(640.0), px(280.0)), None, Modifiers::none());
    chat_view.update(visual_cx, |pane, cx| {
        pane.scroll_to_bottom(cx);
    });
    visual_cx.run_until_parked();

    for _ in 0..40 {
        visual_cx
            .background_executor
            .advance_clock(Duration::from_millis(16));
        let ran = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
        visual_cx.run_until_parked();

        if ran == 0 {
            break;
        }
    }

    minimap_view.read_with(visual_cx, |minimap, _| minimap.reset_render_count());

    for (offset, chunk) in [" alpha", " beta", " gamma", " delta", " epsilon"]
        .into_iter()
        .enumerate()
    {
        let from_revision = 1 + offset as u64;
        let to_revision = from_revision + 1;

        chat_view.update(visual_cx, |pane, cx| {
            pane.apply_patches_batch(
                &[ChatPatch {
                    chat_id: chat.chat_id.clone(),
                    from_revision,
                    to_revision,
                    ops: vec![ViewOp::AppendText {
                        item_id: TranscriptItemId::from("a-16"),
                        delta: chunk.to_string(),
                    }],
                }],
                cx,
            );
        });

        visual_cx.run_until_parked();
    }

    let minimap_renders = minimap_view.read_with(visual_cx, |minimap, _| minimap.render_count());
    assert_eq!(
        minimap_renders, 0,
        "streaming append_text frames must not re-render MinimapView"
    );
}

#[gpui::test]
async fn theme_contrast_non_active_workspace_provider_and_shortcut_recording_pause_hotkeys(
    cx: &mut TestAppContext,
) {
    init_test_app(cx);
    let data_dir = TempDir::new().expect("data dir");
    let ws_a_dir = TempDir::new().expect("ws a dir");
    let ws_b_dir = TempDir::new().expect("ws b dir");

    let bridge = AppRuntime::open_in_memory(data_dir.path()).expect("open bridge");

    let (view, visual_cx) = mount_main_view(bridge.clone(), cx);

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    // 1. ThemeContrast persists in SQLite preferences and rehydrates into a fresh AppState.
    store.update(visual_cx, |store, cx| {
        store.set_contrast(ThemeContrast::Strong, cx);
    });
    assert_eq!(
        store.read_with(visual_cx, |s, _| s.contrast()),
        ThemeContrast::Strong
    );

    let hydrated = bridge
        .rehydrate_state_for_test()
        .await
        .expect("hydrate state");
    let rehydrated_store = visual_cx.update(|window, cx| {
        cx.new(|cx| AppState::hydrate(bridge.clone(), hydrated, window.appearance(), cx))
    });

    assert_eq!(
        rehydrated_store.read_with(visual_cx, |s, _| s.contrast()),
        ThemeContrast::Strong,
        "ThemeContrast::Strong must survive store rehydration"
    );

    // 2. Creating a chat on a non-active workspace uses that workspace's default provider.
    let provider_ids: Vec<ProviderId> = store.read_with(visual_cx, |s, _| {
        s.providers()
            .iter()
            .filter(|p| p.enabled)
            .map(|p| p.id.clone())
            .collect()
    });

    assert!(
        provider_ids.len() >= 2,
        "need at least two enabled providers"
    );
    let provider_a = provider_ids[0].clone();
    let provider_b = provider_ids[1].clone();

    let mut ws_a = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(
                ws_a_dir.path().to_string_lossy().to_string(),
                Some("Workspace A".to_string()),
                cx,
            )
            .expect("add workspace A")
    });

    let mut ws_b = store.update(visual_cx, |store, cx| {
        store
            .add_workspace(
                ws_b_dir.path().to_string_lossy().to_string(),
                Some("Workspace B".to_string()),
                cx,
            )
            .expect("add workspace B")
    });

    ws_a.default_provider_id = Some(provider_a.clone());
    ws_b.default_provider_id = Some(provider_b.clone());

    store.update(visual_cx, |store, cx| {
        store.update_workspace(ws_a.clone(), cx).expect("save ws A");
        store.update_workspace(ws_b.clone(), cx).expect("save ws B");
        store.select_workspace(&ws_a.id, cx);
    });

    let created_in_b = store.update(visual_cx, |store, cx| {
        store
            .create_chat(
                Some(ws_b.id.clone()),
                None,
                Some("Inactive WS Chat".to_string()),
                cx,
            )
            .expect("create chat in non-active workspace B")
    });

    assert_eq!(
        created_in_b.provider_id, provider_b,
        "non-active workspace + must inherit target workspace's default provider"
    );

    // 3. Shortcut recording intercepts already-bound global hotkeys without firing them.
    let initial_sidebar_open = store.read_with(visual_cx, |s, _| s.sidebar_open());

    let overlays = view.read_with(visual_cx, |v, _| v.overlays().clone());
    overlays.update(visual_cx, |o, cx| o.open_settings(cx));

    visual_cx.run_until_parked();
    let settings_dialog = view.read_with(visual_cx, |v, _| v.settings_dialog().clone());
    settings_dialog.update(visual_cx, |d, cx| {
        d.set_section_for_test(SettingsSection::Shortcuts, cx);
    });
    visual_cx.run_until_parked();
    settings_dialog.update(visual_cx, |d, cx| {
        d.scroll_to_offset_y_for_test(px(260.0), cx);
    });
    visual_cx.run_until_parked();
    click_debug(visual_cx, "shortcut-record:nav.quickSearch");

    let toggle_sidebar_keystroke = visual_cx.update(|_window, cx| {
        if cx.platform_info().os == OperatingSystem::Mac {
            "cmd-b"
        } else {
            "ctrl-b"
        }
    });
    visual_cx.simulate_keystrokes(toggle_sidebar_keystroke);
    visual_cx.run_until_parked();

    assert_eq!(
        store.read_with(visual_cx, |s, _| s.sidebar_open()),
        initial_sidebar_open,
        "pressing global ToggleSidebar shortcut during recording must not toggle sidebar"
    );

    let recorded_quick_search = store.read_with(visual_cx, |s, _| {
        s.preferences()
            .keybindings
            .get(ACTION_NAV_QUICK_SEARCH)
            .cloned()
            .flatten()
    });

    assert_eq!(
        recorded_quick_search.as_deref(),
        Some("secondary-b"),
        "already-bound global shortcut must be captured as the recorded binding"
    );
}

#[gpui::test]
async fn shortcut_recording_pauses_global_hotkeys_and_captures_existing_chords(
    cx: &mut TestAppContext,
) {
    init_test_app(cx);
    let temp_dir = TempDir::new().expect("shortcut recording data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open bridge");

    let (view, visual_cx) = mount_main_view(bridge, cx);

    let (store, overlays, settings_dialog) = view.read_with(visual_cx, |v, _| {
        (
            v.state().clone(),
            v.overlays().clone(),
            v.settings_dialog().clone(),
        )
    });

    overlays.update(visual_cx, |o, cx| {
        o.open_settings(cx);
    });
    settings_dialog.update(visual_cx, |d, cx| {
        d.set_section_for_test(SettingsSection::Shortcuts, cx);
    });
    visual_cx.run_until_parked();
    let shortcuts_panel =
        settings_dialog.read_with(visual_cx, |d, _| d.shortcuts_panel_for_test().clone());

    let dispatch_chord = |visual_cx: &mut VisualTestContext, spec: &str| {
        visual_cx.update(|window, cx| {
            let keystroke =
                Keystroke::parse_with_os(spec, cx.platform_info().os).expect("parse keystroke");
            window.dispatch_keystroke(keystroke, cx);
        });
        visual_cx.run_until_parked();
    };

    assert!(store.read_with(visual_cx, |s, _| s.sidebar_open()));
    assert!(!visual_cx.update(|_w, cx| cx.global::<ActiveShortcuts>().is_paused()));

    // 1. Pressing existing ToggleSidebar chord (secondary-b) while recording nav.quickSearch
    // records the chord instead of toggling the sidebar.
    settings_dialog.update(visual_cx, |d, cx| {
        d.scroll_to_offset_y_for_test(px(260.0), cx);
    });
    visual_cx.run_until_parked();
    click_debug(visual_cx, "shortcut-record:nav.quickSearch");
    assert_eq!(
        shortcuts_panel.read_with(visual_cx, |p, _| p.recording_action_for_test()),
        Some(ACTION_NAV_QUICK_SEARCH)
    );
    assert!(visual_cx.update(|_w, cx| cx.global::<ActiveShortcuts>().is_paused()));

    dispatch_chord(visual_cx, "secondary-b");

    assert!(
        store.read_with(visual_cx, |s, _| s.sidebar_open()),
        "recording secondary-b must not trigger ToggleSidebar"
    );
    assert_eq!(
        shortcuts_panel.read_with(visual_cx, |p, _| p.recording_action_for_test()),
        None
    );
    assert!(!visual_cx.update(|_w, cx| cx.global::<ActiveShortcuts>().is_paused()));
    assert_eq!(
        store.read_with(visual_cx, |s, _| {
            s.preferences()
                .keybindings
                .get(ACTION_NAV_QUICK_SEARCH)
                .cloned()
                .flatten()
        }),
        Some("secondary-b".to_string())
    );

    // 2. Pressing OpenSettings chord (secondary-,) while recording workspace.add
    // records the chord without dismissing the Settings dialog.
    click_debug(visual_cx, "shortcut-record:workspace.add");
    assert_eq!(
        shortcuts_panel.read_with(visual_cx, |p, _| p.recording_action_for_test()),
        Some(ACTION_WORKSPACE_ADD)
    );
    assert!(visual_cx.update(|_w, cx| cx.global::<ActiveShortcuts>().is_paused()));

    dispatch_chord(visual_cx, "secondary-,");

    assert!(
        overlays.read_with(visual_cx, |o, _| o.is_settings_open()),
        "recording secondary-, must not close the Settings dialog"
    );
    assert_eq!(
        store.read_with(visual_cx, |s, _| {
            s.preferences()
                .keybindings
                .get(ACTION_WORKSPACE_ADD)
                .cloned()
                .flatten()
        }),
        Some("secondary-,".to_string())
    );
    assert!(!visual_cx.update(|_w, cx| cx.global::<ActiveShortcuts>().is_paused()));

    // 3. Pressing Escape intercepts and cancels recording before Settings closes, resuming hotkeys.
    settings_dialog.update(visual_cx, |d, cx| {
        d.scroll_to_offset_y_for_test(px(0.0), cx);
    });
    visual_cx.run_until_parked();
    click_debug(visual_cx, "shortcut-record:chat.new");
    assert!(visual_cx.update(|_w, cx| cx.global::<ActiveShortcuts>().is_paused()));

    visual_cx.simulate_keystrokes("escape");
    visual_cx.run_until_parked();
    assert!(overlays.read_with(visual_cx, |o, _| o.is_settings_open()));
    assert_eq!(
        shortcuts_panel.read_with(visual_cx, |p, _| p.recording_action_for_test()),
        None
    );
    assert!(!visual_cx.update(|_w, cx| cx.global::<ActiveShortcuts>().is_paused()));

    // 4. Switching away from Shortcuts while recording stops recording and restores global hotkeys.
    click_debug(visual_cx, "shortcut-record:chat.new");
    assert!(visual_cx.update(|_w, cx| cx.global::<ActiveShortcuts>().is_paused()));
    click_debug(visual_cx, "settings-nav-item:General");
    assert_eq!(
        shortcuts_panel.read_with(visual_cx, |p, _| p.recording_action_for_test()),
        None
    );
    assert!(!visual_cx.update(|_w, cx| cx.global::<ActiveShortcuts>().is_paused()));

    // 5. After resetting bindings, global hotkeys fire normally again.
    store.update(visual_cx, |s, cx| {
        s.reset_all_keybindings(cx);
    });
    visual_cx.run_until_parked();
    dispatch_chord(visual_cx, "secondary-b");
    assert!(
        !store.read_with(visual_cx, |s, _| s.sidebar_open()),
        "global ToggleSidebar shortcut must resume working after recording stops"
    );
}

#[gpui::test]
async fn desktop_consensus_shortcuts_zoom_tabs_focus_model_picker_archive_and_stop(
    cx: &mut TestAppContext,
) {
    let temp_dir = TempDir::new().expect("temp data dir");
    let bridge = AppRuntime::open_in_memory(temp_dir.path()).expect("open in-memory bridge");
    init_test_app(cx);

    // 1. Default shortcuts must have zero conflicts on macOS, Windows, and Linux.
    let defaults = BTreeMap::new();

    for os in [
        OperatingSystem::Mac,
        OperatingSystem::Windows,
        OperatingSystem::Linux,
    ] {
        assert!(
            find_shortcut_conflicts(&defaults, os).is_empty(),
            "default shortcuts must have no conflicts on {os:?}"
        );
    }

    let (view, visual_cx) = mount_main_view(bridge, cx);
    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    let (ws, chat_1, chat_2) = store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                "/tmp/nmd-shortcuts-test".to_string(),
                Some("Shortcuts".to_string()),
                cx,
            )
            .expect("add workspace");

        let chat_1 = store
            .create_chat(Some(ws.id.clone()), None, Some("First".to_string()), cx)
            .expect("chat_1");
        let chat_2 = store
            .create_chat(Some(ws.id.clone()), None, Some("Second".to_string()), cx)
            .expect("chat_2");

        (ws, chat_1, chat_2)
    });

    visual_cx.run_until_parked();

    // Focus the MainView root (outside composer input).
    let root_focus = view.read_with(visual_cx, |main_view, cx| main_view.focus_handle(cx));
    visual_cx.update(|window, cx| {
        window.focus(&root_focus, cx);
    });
    visual_cx.run_until_parked();

    let mod_prefix = if visual_cx.update(|_, cx| cx.platform_info().os == OperatingSystem::Mac) {
        "cmd"
    } else {
        "ctrl"
    };

    // 2. Font size zoom in / out / reset via shortcuts.
    let (init_chat_fs, init_tx_fs) = store.read_with(visual_cx, |s, _| {
        (
            s.preferences().font_size,
            s.preferences().transcript_font_size,
        )
    });

    visual_cx.simulate_keystrokes(&format!("{mod_prefix}-="));
    visual_cx.run_until_parked();

    let (after_in_chat, after_in_tx) = store.read_with(visual_cx, |s, _| {
        (
            s.preferences().font_size,
            s.preferences().transcript_font_size,
        )
    });
    assert_eq!(after_in_chat, init_chat_fs + 1.0);
    assert_eq!(after_in_tx, init_tx_fs + 1.0);
    visual_cx.simulate_keystrokes(&format!("{mod_prefix}--"));
    visual_cx.simulate_keystrokes(&format!("{mod_prefix}--"));
    visual_cx.run_until_parked();

    let (after_out_chat, after_out_tx) = store.read_with(visual_cx, |s, _| {
        (
            s.preferences().font_size,
            s.preferences().transcript_font_size,
        )
    });
    assert_eq!(after_out_chat, init_chat_fs - 1.0);
    assert_eq!(after_out_tx, init_tx_fs - 1.0);
    visual_cx.simulate_keystrokes(&format!("{mod_prefix}-0"));
    visual_cx.run_until_parked();

    let (after_reset_chat, after_reset_tx) = store.read_with(visual_cx, |s, _| {
        (
            s.preferences().font_size,
            s.preferences().transcript_font_size,
        )
    });
    assert_eq!(after_reset_chat, init_chat_fs);
    assert_eq!(after_reset_tx, init_tx_fs);

    // 3. Ctrl+Tab / Ctrl+Shift+Tab cycle workspace tabs.
    assert_eq!(
        store.read_with(visual_cx, |s, _| s.active_chat_id().cloned()),
        Some(chat_2.chat_id.clone())
    );
    visual_cx.simulate_keystrokes("ctrl-tab");
    visual_cx.run_until_parked();
    assert_eq!(
        store.read_with(visual_cx, |s, _| s.active_chat_id().cloned()),
        Some(chat_1.chat_id.clone())
    );

    visual_cx.simulate_keystrokes("ctrl-shift-tab");
    visual_cx.run_until_parked();
    assert_eq!(
        store.read_with(visual_cx, |s, _| s.active_chat_id().cloned()),
        Some(chat_2.chat_id.clone())
    );

    // 4. Ctrl/Cmd+L focuses the composer input when no message text is selected.
    visual_cx.update(|window, cx| {
        window.focus(&root_focus, cx);
    });
    visual_cx.run_until_parked();
    let composer_focus = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_focus_handle(cx)
    });
    assert!(!visual_cx.update(|window, _| composer_focus.is_focused(window)));

    visual_cx.simulate_keystrokes(&format!("{mod_prefix}-l"));
    visual_cx.run_until_parked();
    assert!(
        visual_cx.update(|window, _| composer_focus.is_focused(window)),
        "secondary-l must focus the composer input"
    );

    // 5. Ctrl/Cmd+Shift+M toggles the model options picker when model options exist.
    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });

    let model_slots = ViewSlots {
        phase: ChatPhase::Ready,
        config_options: vec![ChatConfigOption::select(
            "model",
            "Model",
            "sonnet",
            vec![
                ConfigSelectOption::new("sonnet", "Claude Sonnet"),
                ConfigSelectOption::new("opus", "Claude Opus"),
            ],
        )],
        ..ViewSlots::default()
    };

    composer.update(visual_cx, |c, cx| {
        c.sync_session(
            ComposerSessionState::from_slots(
                Some(ws.clone()),
                chat_2.provider_id.clone(),
                chat_2.provider_type,
                true,
                &model_slots,
                false,
            ),
            cx,
        );
    });

    visual_cx.run_until_parked();
    assert!(!composer.read_with(visual_cx, |c, cx| c.is_model_dropdown_open_for_test(cx)));
    visual_cx.simulate_keystrokes(&format!("{mod_prefix}-shift-m"));
    visual_cx.run_until_parked();
    assert!(
        composer.read_with(visual_cx, |c, cx| c.is_model_dropdown_open_for_test(cx)),
        "secondary-shift-m must open the model picker"
    );

    visual_cx.simulate_keystrokes(&format!("{mod_prefix}-shift-m"));
    visual_cx.run_until_parked();
    assert!(
        !composer.read_with(visual_cx, |c, cx| c.is_model_dropdown_open_for_test(cx)),
        "pressing secondary-shift-m again must close the model picker"
    );

    // 6. Global Escape when focused outside composer closes FindBar first before stopping.
    visual_cx.update(|window, cx| {
        window.focus(&root_focus, cx);
    });
    visual_cx.run_until_parked();

    visual_cx.simulate_keystrokes(&format!("{mod_prefix}-f"));
    visual_cx.run_until_parked();

    let chat_pane = view
        .read_with(visual_cx, |v, cx| {
            v.workspace_view().read(cx).active_chat_view()
        })
        .expect("active chat pane");
    assert!(chat_pane.read_with(visual_cx, |p, _| p.is_find_open()));
    visual_cx.update(|window, cx| {
        window.focus(&root_focus, cx);
    });
    visual_cx.run_until_parked();

    visual_cx.simulate_keystrokes("escape");
    visual_cx.run_until_parked();
    assert!(
        !chat_pane.read_with(visual_cx, |p, _| p.is_find_open()),
        "global Escape should close an open FindBar first"
    );

    // 7. Ctrl/Cmd+Shift+A ignores an empty chat and archives once it has content.
    visual_cx.simulate_keystrokes(&format!("{mod_prefix}-shift-a"));
    visual_cx.run_until_parked();

    store.read_with(visual_cx, |s, _| {
        let remaining: Vec<ChatId> = s
            .chats()
            .iter()
            .filter(|c| c.workspace_id == ws.id)
            .map(|c| c.chat_id.clone())
            .collect();

        assert_eq!(
            remaining,
            vec![chat_2.chat_id.clone(), chat_1.chat_id.clone()],
            "archive shortcut must not archive an empty chat tab"
        );
    });

    store.update(visual_cx, |store, cx| {
        store.sync_chat_updated_at(&chat_2.chat_id, now_ms(), cx);
    });
    visual_cx.run_until_parked();

    visual_cx.simulate_keystrokes(&format!("{mod_prefix}-shift-a"));
    visual_cx.run_until_parked();

    store.read_with(visual_cx, |s, _| {
        let remaining: Vec<ChatId> = s
            .chats()
            .iter()
            .filter(|c| c.workspace_id == ws.id)
            .map(|c| c.chat_id.clone())
            .collect();
        assert_eq!(remaining, vec![chat_1.chat_id.clone()]);
    });
}

#[gpui::test]
async fn find_in_chat_routes_to_subagent_sheet_and_escape_closes_find_first(
    cx: &mut TestAppContext,
) {
    init_test_app(cx);
    let data_dir = TempDir::new().expect("data dir");
    let project_dir = TempDir::new().expect("project dir");

    let state = Arc::new(ScriptedSubagentState {
        events_tx: Mutex::new(None),
        turn_release: Mutex::new(None),
        stopped_subagents: Mutex::new(Vec::new()),
    });
    let state_for_factory = Arc::clone(&state);

    let bridge = AppRuntime::open_in_memory_with_factory(
        data_dir.path(),
        Some(simple_client_factory(move |tx| {
            *state_for_factory.events_tx.lock() = Some(tx);
            ScriptedSubagentClient {
                state: Arc::clone(&state_for_factory),
            }
        })),
    )
    .expect("open runtime bridge");
    let (view, visual_cx) = mount_main_view_raw(bridge.clone(), cx);

    assert!(
        pump_until(visual_cx, |vcx| {
            view.read_with(vcx, |v, cx| v.state().read(cx).runtime_ready())
        })
        .await,
        "runtime must boot"
    );

    let store = view.read_with(visual_cx, |v, _| v.state().clone());

    store.update(visual_cx, |store, cx| {
        let ws = store
            .add_workspace(
                project_dir.path().to_string_lossy().to_string(),
                Some("SubagentFindRepo".to_string()),
                cx,
            )
            .expect("add workspace");

        store
            .create_chat(
                Some(ws.id),
                None,
                Some("Subagent Find Test".to_string()),
                cx,
            )
            .expect("create chat");
    });

    visual_cx.run_until_parked();
    let composer = view.read_with(visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_view().clone()
    });
    composer.update_in(visual_cx, |composer, window, cx| {
        composer.set_draft_text("Inspect subagent transcript", window, cx);
        composer.submit_current(window, cx);
    });
    assert!(
        pump_until(visual_cx, |_| state.events_tx.lock().is_some()).await,
        "mock client must start and expose events channel"
    );

    let tx = state.events_tx.lock().as_ref().expect("events tx").clone();
    let mut delta = SubagentDelta::new(SubagentId::from("provisional:find-1"));
    delta.label = Some("Searchable Worker".to_string());
    delta.status = Some(SubagentStatus::Running);
    delta.started_at_ms = Some(now_ms());
    delta.has_transcript = Some(true);
    tx.send(ClientEvent::SubagentUpserted(delta))
        .expect("send subagent");

    assert!(
        pump_until(visual_cx, |vcx| {
            vcx.debug_bounds("subagent-card:provisional:find-1")
                .is_some()
        })
        .await,
        "subagent card must render"
    );

    click_debug_no_park(visual_cx, "subagent-card-open:provisional:find-1");

    assert!(
        pump_until(visual_cx, |vcx| {
            vcx.debug_bounds("subagent-sheet-drawer").is_some()
        })
        .await,
        "SubagentSheet must open"
    );

    tx.send(ClientEvent::SubagentTranscript {
        subagent_id: SubagentId::from("provisional:find-1"),
        parent_subagent_id: None,
        event: TranscriptEvent::AssistantTextDelta(
            "Subagent searchable token alpha-99".to_string(),
        ),
    })
    .expect("send subagent transcript delta");

    assert!(
        pump_until(visual_cx, |vcx| {
            view.read_with(vcx, |v, cx| {
                v.workspace_view()
                    .read(cx)
                    .subagent_sheet()
                    .is_some_and(|sheet| sheet.read(cx).chat_view().read(cx).row_count() > 0)
            })
        })
        .await,
        "SubagentSheet must render transcript rows before find"
    );

    let main_chat_view = view
        .read_with(visual_cx, |v, cx| {
            v.workspace_view().read(cx).active_chat_view()
        })
        .expect("main chat view");

    let subagent_chat_view = view.read_with(visual_cx, |v, cx| {
        v.workspace_view()
            .read(cx)
            .subagent_sheet()
            .expect("open subagent sheet")
            .read(cx)
            .chat_view()
            .clone()
    });

    let mod_prefix = visual_cx.update(|_w, cx| {
        if cx.platform_info().os == OperatingSystem::Mac {
            "cmd"
        } else {
            "ctrl"
        }
    });

    visual_cx.simulate_keystrokes(&format!("{mod_prefix}-f"));
    visual_cx.run_until_parked();
    assert!(
        subagent_chat_view.read_with(visual_cx, |p, _| p.is_find_open()),
        "FindInChat while SubagentSheet is open must open the SubagentSheet FindBar"
    );
    assert!(
        !main_chat_view.read_with(visual_cx, |p, _| p.is_find_open()),
        "FindInChat while SubagentSheet is open must not open the main chat FindBar"
    );

    // First Escape closes only the SubagentSheet FindBar while keeping the sheet open.
    visual_cx.simulate_keystrokes("escape");
    visual_cx.run_until_parked();

    assert!(
        !subagent_chat_view.read_with(visual_cx, |p, _| p.is_find_open()),
        "first Escape must close the SubagentSheet FindBar"
    );
    assert!(
        view.read_with(visual_cx, |v, cx| v
            .workspace_view()
            .read(cx)
            .subagent_sheet()
            .is_some()),
        "first Escape must keep SubagentSheet open after closing its FindBar"
    );

    // Second Escape closes the SubagentSheet itself.
    visual_cx.simulate_keystrokes("escape");
    visual_cx.run_until_parked();

    assert!(
        view.read_with(visual_cx, |v, cx| v
            .workspace_view()
            .read(cx)
            .subagent_sheet()
            .is_none()),
        "second Escape must close SubagentSheet once FindBar is closed"
    );
}
