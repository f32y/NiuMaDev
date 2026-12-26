use std::collections::BTreeMap;
use std::path::Path;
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
use nmd_protocol::chat::{ChatPatch, ChatPhase, ChatSnapshot, SubagentStatus, ViewOp, ViewSlots};
use nmd_protocol::fixtures::{
    ChatSnapshotBuilder, assistant_msg_at, select_config_option, user_msg_at,
};
use nmd_protocol::provider::ProviderType;
use nmd_protocol::workspace::ChatLifecycle;
use nmd_storage::preferences::ThemeContrastPreference;
use nmd_storage::records::{ChatRecord, GlobalSearchScope};
use nmd_ui::OverlayMotion;
use parking_lot::Mutex;
use tempfile::TempDir;

use super::super::test_support::{
    AppTestHarness, pump_until, test_chat_record, test_workspace_config,
};
use super::helpers::{ScriptedSubagentClient, ScriptedSubagentState};
use crate::app_runtime::now_ms;
use crate::app_state::AppState;
use crate::menus::build_app_menus;
use crate::shortcuts::{
    ACTION_NAV_QUICK_SEARCH, ACTION_WORKSPACE_ADD, ActiveShortcuts, FindInChat, apply_keybindings,
    find_shortcut_conflicts, shortcut_display_label,
};
use crate::views::composer_view::ComposerSessionState;
use crate::views::settings_dialog::SettingsSection;

#[gpui::test]
async fn quick_search_dialog_renders_centered_filters_and_selects_match(cx: &mut TestAppContext) {
    let mut h = AppTestHarness::new(cx);
    let store = h.store();
    let overlays = h.overlays();
    let quick_search = h.view.update(h.visual_cx, |v, cx| v.quick_search(cx));

    let (ws, chat_alpha) = h.create_workspace_and_chat(
        Path::new("/tmp/search-repo"),
        Some("SearchRepo"),
        None,
        Some("Refactor Renderer"),
    );
    let chat_beta = h.create_chat(&ws.id, None, Some("Audit Storage"));
    store.update(h.visual_cx, |store, _| {
        store.ensure_chat_persisted(&chat_alpha.chat_id);
        store.ensure_chat_persisted(&chat_beta.chat_id);
    });

    overlays.update(h.visual_cx, |overlays, cx| {
        overlays.open_quick_search(cx);
    });
    h.park();

    let modal_bounds = h
        .bounds("modal-card:quick-search-modal")
        .expect("quick search modal should render");
    assert!(
        f32::from(modal_bounds.size.width) >= 500.0,
        "quick search modal must render at full width, got {modal_bounds:?}"
    );
    assert!(
        f32::from(modal_bounds.origin.x) > 100.0,
        "quick search modal must be centered, got {modal_bounds:?}"
    );

    let search_task = quick_search.update_in(h.visual_cx, |dialog, window, cx| {
        dialog.set_query_for_test("Renderer", window, cx)
    });
    search_task.await;
    quick_search.update_in(h.visual_cx, |dialog, _window, cx| {
        assert_eq!(dialog.match_count(cx), 1);
        dialog.activate_selected(cx);
    });
    h.park();

    assert_eq!(
        store.read_with(h.visual_cx, |store, _| store.active_chat_id().cloned()),
        Some(chat_alpha.chat_id)
    );
    assert!(!overlays.read_with(h.visual_cx, |overlays, _| overlays.is_quick_search_open()));
    assert!(overlays.read_with(h.visual_cx, |overlays, _| {
        overlays.is_quick_search_mounted()
    }));

    let exit_ms = OverlayMotion::DIALOG_EXIT_DURATION.as_millis() as u64 + 50;
    let _ = h.step_frame(exit_ms);

    assert_eq!(
        h.step_frame(0),
        0,
        "unmounted SettingsDialog must not leave pending animation frames"
    );
    assert!(!overlays.read_with(h.visual_cx, |overlays, _| {
        overlays.is_quick_search_mounted()
    }));
}

#[gpui::test]
async fn quick_search_dialog_searches_transcript_content_filters_and_reopens_archived(
    cx: &mut TestAppContext,
) {
    let mut h = AppTestHarness::new(cx);
    let store = h.store();
    let overlays = h.overlays();
    let quick_search = h.view.update(h.visual_cx, |v, cx| v.quick_search(cx));

    let (ws, _chat_open) = h.create_workspace_and_chat(
        Path::new("/tmp/global-search-repo"),
        Some("NiuMaDev"),
        None,
        Some("GPUI UI Review"),
    );
    let chat_archived = h.create_chat(&ws.id, None, Some("iOS App 检查"));

    store.update(h.visual_cx, |store, cx| {
        store
            .archive_chat(&chat_archived.chat_id, cx)
            .expect("archive second chat");
    });

    {
        let db = h.runtime.db_for_test();
        let archived_id = chat_archived.chat_id.clone();

        db.write(move |db| {
            db.append_transcript_items(
                &archived_id,
                0,
                &[
                    user_msg_at("u-arch-1", 1, "修复 macOS 测试编译警告", 2_001),
                    assistant_msg_at(
                        "a-arch-1",
                        1,
                        "UniFFI 核心 + SwiftUI + TestFlight 打包脚本验证通过。",
                        false,
                        2_002,
                    ),
                ],
            )
        })
        .await
        .expect("seed archived transcript");
    }

    overlays.update(h.visual_cx, |overlays, cx| {
        overlays.open_quick_search(cx);
    });
    h.park();

    // 1. Substring content match ("test" hits "TestFlight" inside archived chat) with highlight ranges
    let search_task = quick_search.update_in(h.visual_cx, |dialog, window, cx| {
        dialog.set_query_for_test("test", window, cx)
    });
    search_task.await;

    quick_search.update_in(h.visual_cx, |dialog, _window, cx| {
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
    let search_task = quick_search.update_in(h.visual_cx, |dialog, window, cx| {
        dialog.set_query_for_test("修复", window, cx)
    });
    search_task.await;

    quick_search.update_in(h.visual_cx, |dialog, _window, cx| {
        assert_eq!(dialog.match_count(cx), 1);
        assert_eq!(
            dialog.response_for_test().conversations[0].matched_item_id,
            Some(TranscriptItemId::from("u-arch-1"))
        );
    });

    // 3. Filtering out archived or enabling titles_only excludes the archived content hit
    for (include_archived, titles_only, expected) in
        [(false, false, 0), (true, true, 0), (true, false, 1)]
    {
        let search_task = quick_search.update_in(h.visual_cx, |dialog, _window, cx| {
            dialog.set_filters_for_test(true, include_archived, titles_only, false, cx)
        });
        search_task.await;
        assert_eq!(
            quick_search.read_with(h.visual_cx, |dialog, cx| dialog.match_count(cx)),
            expected
        );
    }

    // 4. Switching scope to Workspaces searches workspaces instead of conversations
    quick_search
        .update_in(h.visual_cx, |dialog, _window, cx| {
            dialog.set_scope_for_test(GlobalSearchScope::Workspaces, cx)
        })
        .await;

    let search_task = quick_search.update_in(h.visual_cx, |dialog, window, cx| {
        dialog.set_query_for_test("NiuMaDev", window, cx)
    });
    search_task.await;
    quick_search.read_with(h.visual_cx, |dialog, _| {
        assert_eq!(dialog.response_for_test().workspaces.len(), 1);
        assert!(dialog.response_for_test().conversations.is_empty());
    });

    quick_search
        .update_in(h.visual_cx, |dialog, _window, cx| {
            dialog.set_scope_for_test(GlobalSearchScope::Conversations, cx)
        })
        .await;

    let search_task = quick_search.update_in(h.visual_cx, |dialog, window, cx| {
        dialog.set_query_for_test("TestFlight", window, cx)
    });
    search_task.await;

    quick_search.update_in(h.visual_cx, |dialog, _window, cx| {
        assert_eq!(dialog.match_count(cx), 1);

        // Activating the archived hit reopens it and switches active chat
        dialog.activate_selected(cx);
    });

    assert!(
        pump_until(h.visual_cx, |vcx| {
            store.read_with(vcx, |store, _| store.active_chat_id().cloned())
                == Some(chat_archived.chat_id.clone())
        })
        .await,
        "activating archived search hit should reopen it and switch active chat"
    );

    assert_eq!(
        store.read_with(h.visual_cx, |store, _| store.active_chat_id().cloned()),
        Some(chat_archived.chat_id)
    );
    assert!(!overlays.read_with(h.visual_cx, |overlays, _| overlays.is_quick_search_open()));
}

#[gpui::test]
async fn find_in_chat_shortcut_opens_find_bar_and_loads_earlier_history_matches(
    cx: &mut TestAppContext,
) {
    // Seed workspace, chat, and 120 transcript items before mounting MainView so the initial
    // 100-item tail window leaves seq 0..20 unloaded in SQLite.
    let mut h = AppTestHarness::builder()
        .seed_db(|db, _root| {
            let ws =
                test_workspace_config("ws-find-chat", "FindRepo", "/tmp/find-chat-repo", 1_000);
            db.upsert_workspace(&ws, None)?;

            let chat = ChatRecord {
                updated_at_ms: 2_000,
                last_activity_at_ms: Some(2_000),
                ..test_chat_record(
                    "chat-find-long",
                    &ws.id,
                    ProviderType::Claude,
                    "/tmp/find-chat-repo",
                    "Long Find Chat",
                    1_000,
                )
            };
            db.upsert_chat(&chat)?;

            let items = (0..120u32)
                .map(|seq| {
                    let id = format!("item-{seq}");
                    let turn = (seq / 2) + 1;
                    let ts = 1_000 + u64::from(seq);

                    let text = if seq == 5 {
                        "Early needle_marker_alpha inside unloaded history".to_string()
                    } else if seq == 115 {
                        "Recent needle_marker_alpha inside loaded tail".to_string()
                    } else {
                        format!("Regular transcript filler message #{seq}")
                    };

                    if seq % 2 == 0 {
                        user_msg_at(id, turn, text, ts)
                    } else {
                        assistant_msg_at(id, turn, text, false, ts)
                    }
                })
                .collect::<Vec<_>>();

            db.append_transcript_items(&chat.chat_id, 0, &items)
        })
        .mount(cx);

    let workspace_view = h
        .view
        .read_with(h.visual_cx, |mv, _| mv.workspace_view().clone());

    assert!(
        pump_until(h.visual_cx, |vcx| {
            workspace_view
                .read_with(vcx, |ws, _| ws.active_chat_view())
                .is_some_and(|pane| pane.read_with(vcx, |p, _| p.items().len() == 100))
        })
        .await,
        "initial 100-item transcript tail should hydrate before find-in-chat"
    );

    h.visual_cx.update(|window, cx| {
        window.dispatch_action(Box::new(FindInChat), cx);
    });
    h.park();
    let pane = h.active_chat_view();
    assert!(pane.read_with(h.visual_cx, |pane, _| pane.is_find_open()));

    pane.update(h.visual_cx, |pane, cx| {
        pane.set_find_query("needle_marker_alpha", cx);
    });
    h.visual_cx
        .background_executor
        .advance_clock(Duration::from_millis(100));

    assert!(
        pump_until(h.visual_cx, |vcx| {
            pane.read_with(vcx, |pane, _| pane.find_earlier_match_count() == 1)
        })
        .await,
        "earlier unloaded SQLite match count should arrive"
    );

    // 1 match in the loaded tail + 1 earlier match reported from SQLite unloaded history.
    assert_eq!(
        pane.read_with(h.visual_cx, |pane, _| pane.find_match_count()),
        1
    );
    assert_eq!(
        pane.read_with(h.visual_cx, |pane, _| pane.find_earlier_match_count()),
        1
    );

    // Moving backwards from match 0 automatically loads the earlier page containing seq 5.
    pane.update(h.visual_cx, |pane, cx| {
        pane.find_prev(cx);
    });

    assert!(
        pump_until(h.visual_cx, |vcx| {
            pane.read_with(vcx, |pane, _| pane.find_match_count() == 2)
        })
        .await,
        "find_prev should load earlier history page containing seq 5"
    );

    assert_eq!(
        pane.read_with(h.visual_cx, |pane, _| pane.find_match_count()),
        2
    );
    assert_eq!(
        pane.read_with(h.visual_cx, |pane, _| pane.find_earlier_match_count()),
        0
    );
    assert_eq!(
        pane.read_with(h.visual_cx, |pane, _| pane.find_active_index()),
        Some(0)
    );
}

#[gpui::test]
async fn keyboard_shortcuts_and_localized_menus_drive_main_view_actions(cx: &mut TestAppContext) {
    let mut h = AppTestHarness::new(cx);
    let store = h.store();
    let overlays = h.overlays();

    let en_menu_titles: Vec<String> = h.visual_cx.update(|_window, cx| {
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

    assert!(dispatch(h.visual_cx, "secondary-k"));
    assert!(overlays.read_with(h.visual_cx, |o, _| o.is_quick_search_open()));

    assert!(dispatch(h.visual_cx, "secondary-k"));
    assert!(!overlays.read_with(h.visual_cx, |o, _| o.is_quick_search_open()));

    assert!(dispatch(h.visual_cx, "secondary-,"));
    assert!(overlays.read_with(h.visual_cx, |o, _| o.is_settings_open()));

    assert!(dispatch(h.visual_cx, "secondary-,"));
    assert!(!overlays.read_with(h.visual_cx, |o, _| o.is_settings_open()));

    assert!(store.read_with(h.visual_cx, |s, _| s.sidebar_open()));
    assert!(dispatch(h.visual_cx, "secondary-b"));
    assert!(!store.read_with(h.visual_cx, |s, _| s.sidebar_open()));
    assert!(dispatch(h.visual_cx, "secondary-b"));
    assert!(store.read_with(h.visual_cx, |s, _| s.sidebar_open()));

    // With no workspace added yet, New Chat opens Add Workspace modal.
    assert!(dispatch(h.visual_cx, "secondary-n"));
    assert!(overlays.read_with(h.visual_cx, |o, _| o.is_add_workspace_open()));
    overlays.update(h.visual_cx, |o, cx| o.dismiss_dialogs(cx));
    h.park();

    // Switching locale updates menu titles cleanly.
    store.update(h.visual_cx, |s, cx| s.toggle_locale(cx));
    h.park();

    let zh_menu_titles: Vec<String> = h.visual_cx.update(|_window, cx| {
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
    h.visual_cx.update(|_window, cx| {
        apply_keybindings(&overrides, cx);
    });

    let label = h
        .visual_cx
        .update(|_window, cx| shortcut_display_label(ACTION_NAV_QUICK_SEARCH, cx));
    assert!(
        matches!(label.as_deref(), Some("⌘P" | "Ctrl+P")),
        "expected formatted shortcut label for override, got {label:?}"
    );

    assert!(dispatch(h.visual_cx, "secondary-p"));
    assert!(overlays.read_with(h.visual_cx, |o, _| o.is_quick_search_open()));
}

fn build_multi_turn_snapshot(chat_id: &ChatId, turn_count: usize) -> ChatSnapshot {
    let mut items = Vec::with_capacity(turn_count * 2);

    for turn_idx in 0..turn_count {
        let turn_num = (turn_idx + 1) as u32;
        let base_ts = 1_700_000_000_000 + (turn_idx as u64) * 5_000;

        items.push(user_msg_at(
            format!("u-{turn_num}"),
            turn_num,
            format!("Question for turn {turn_num}: explain layout bounds and scroll behavior"),
            base_ts,
        ));

        items.push(assistant_msg_at(
            format!("a-{turn_num}"),
            turn_num,
            format!(
                "Answer for turn {turn_num}.\n\n\
                 Paragraph one detailing virtual list behavior, item bounds, and frame probes.\n\n\
                 Paragraph two verifying vertical spacing so multiple turns span several screens.\n\n\
                 Paragraph three rounding out turn {turn_num} height cleanly."
            ),
            false,
            base_ts + 500,
        ));
    }

    ChatSnapshotBuilder::new(chat_id.clone())
        .revision(1)
        .phase(ChatPhase::Ready)
        .title("Minimap Test")
        .items(items)
        .build()
}

#[gpui::test]
async fn minimap_caps_resting_bars_expands_on_hover_and_stretches_fisheye(cx: &mut TestAppContext) {
    let mut h = AppTestHarness::new(cx);

    let (_ws, chat) = h.create_workspace_and_chat(
        Path::new("/tmp/minimap-repo"),
        Some("Minimap"),
        None,
        Some("Minimap Chat"),
    );

    let chat_view = h.active_chat_view();
    let minimap_view = h.view.read_with(h.visual_cx, |v, cx| {
        v.workspace_view().read(cx).minimap_view().clone()
    });

    chat_view.update(h.visual_cx, |pane, cx| {
        pane.apply_snapshot(build_multi_turn_snapshot(&chat.chat_id, 24), cx);
    });
    h.park();

    let minimap_bounds = h
        .bounds("transcript-minimap")
        .expect("minimap rail bounds must render for >= 2 turns");
    let resting = minimap_view.read_with(h.visual_cx, |minimap, _| minimap.debug_snapshot());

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
        h.bounds("transcript-minimap-preview").is_none(),
        "preview card must stay hidden when not hovered"
    );

    // Reset ChatView render count to prove hovering & animating MinimapView causes 0 ChatView re-renders.
    chat_view.read_with(h.visual_cx, |pane, _| pane.reset_render_count());

    // Hover over the center of the minimap rail to trigger spring expansion + fisheye stretch.
    h.visual_cx
        .simulate_mouse_move(minimap_bounds.center(), None, Modifiers::none());
    h.park();

    // Advance one frame and verify smooth fade-in expansion is in motion.
    assert!(
        h.step_frame(24) > 0,
        "hover expansion must schedule spring frames"
    );
    let mid = minimap_view.read_with(h.visual_cx, |minimap, _| minimap.debug_snapshot());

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
    h.drain_animations(40, 16);

    let expanded = minimap_view.read_with(h.visual_cx, |minimap, _| minimap.debug_snapshot());
    assert_eq!(
        expanded.visible_bar_count, 24,
        "hovering must fade in additional bars beyond 15"
    );
    assert_eq!(
        expanded.active_bar_count, 1,
        "strictly one bar must be highlighted when expanded"
    );

    assert!(
        h.bounds("transcript-minimap-preview").is_some(),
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
    let chat_renders_during_hover = chat_view.read_with(h.visual_cx, |pane, _| pane.render_count());
    assert_eq!(
        chat_renders_during_hover, 0,
        "MinimapView hover/spring frames must not re-render ChatView"
    );

    // Move cursor away and verify smooth fade-out collapse back to 15 bars.
    h.visual_cx
        .simulate_mouse_move(point(px(640.0), px(280.0)), None, Modifiers::none());
    h.park();
    h.drain_animations(40, 16);

    let collapsed = minimap_view.read_with(h.visual_cx, |minimap, _| minimap.debug_snapshot());
    assert_eq!(collapsed.visible_bar_count, MINIMAP_RESTING_MAX_BARS);
    assert_eq!(collapsed.active_bar_count, 1);
    assert!(h.bounds("transcript-minimap-preview").is_none());

    // Under reduce_motion, hovering snaps immediately to expanded bars with 0 scheduled frames.
    h.visual_cx.update(|_window, cx| cx.set_reduce_motion(true));
    let minimap_bounds = h.bounds("transcript-minimap").expect("minimap bounds");
    h.visual_cx
        .simulate_mouse_move(minimap_bounds.center(), None, Modifiers::none());
    h.park();
    let snapped = minimap_view.read_with(h.visual_cx, |minimap, _| minimap.debug_snapshot());
    assert_eq!(snapped.visible_bar_count, 24);
    assert!((snapped.expand_progress - 1.0).abs() < 0.001);
    assert_eq!(h.step_frame(0), 0);
}

#[gpui::test]
async fn minimap_tracks_exact_scroll_position_jumps_and_isolates_streaming(
    cx: &mut TestAppContext,
) {
    let mut h = AppTestHarness::new(cx);

    let (_ws, chat) = h.create_workspace_and_chat(
        Path::new("/tmp/minimap-scroll-repo"),
        Some("Scroll"),
        None,
        Some("Scroll Chat"),
    );

    let chat_view = h.active_chat_view();
    let minimap_view = h.view.read_with(h.visual_cx, |v, cx| {
        v.workspace_view().read(cx).minimap_view().clone()
    });

    chat_view.update(h.visual_cx, |pane, cx| {
        pane.apply_snapshot(build_multi_turn_snapshot(&chat.chat_id, 16), cx);
    });
    h.park();

    // Initially at bottom: turn 15 active, strictly 1 bar highlighted.
    let at_bottom = minimap_view.read_with(h.visual_cx, |minimap, _| minimap.debug_snapshot());
    assert_eq!(at_bottom.active_turn_index, Some(15));
    assert_eq!(at_bottom.active_bar_count, 1);

    // Scroll to top: turn 0 active, strictly 1 bar highlighted.
    chat_view.update(h.visual_cx, |pane, cx| {
        pane.scroll_to_top(cx);
    });
    h.park();
    let at_top = minimap_view.read_with(h.visual_cx, |minimap, _| minimap.debug_snapshot());
    assert_eq!(at_top.active_turn_index, Some(0));
    assert_eq!(at_top.active_bar_count, 1);

    // Click the center of the minimap rail -> jumps cleanly to a middle turn and stays accurate.
    h.click("transcript-minimap");
    h.drain_animations(20, 16);

    let at_mid = minimap_view.read_with(h.visual_cx, |minimap, _| minimap.debug_snapshot());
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
    h.visual_cx
        .simulate_mouse_move(point(px(640.0), px(280.0)), None, Modifiers::none());
    chat_view.update(h.visual_cx, |pane, cx| {
        pane.scroll_to_bottom(cx);
    });
    h.park();
    h.drain_animations(40, 16);

    minimap_view.read_with(h.visual_cx, |minimap, _| minimap.reset_render_count());

    for (offset, chunk) in [" alpha", " beta", " gamma", " delta", " epsilon"]
        .into_iter()
        .enumerate()
    {
        let from_revision = 1 + offset as u64;
        let to_revision = from_revision + 1;

        chat_view.update(h.visual_cx, |pane, cx| {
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

        h.park();
    }

    let minimap_renders = minimap_view.read_with(h.visual_cx, |minimap, _| minimap.render_count());
    assert_eq!(
        minimap_renders, 0,
        "streaming append_text frames must not re-render MinimapView"
    );
}

#[gpui::test]
async fn theme_contrast_non_active_workspace_provider_and_shortcut_recording_pause_hotkeys(
    cx: &mut TestAppContext,
) {
    let ws_a_dir = TempDir::new().expect("ws a dir");
    let ws_b_dir = TempDir::new().expect("ws b dir");
    let mut h = AppTestHarness::new(cx);
    let store = h.store();

    // 1. ThemeContrastPreference persists in SQLite preferences and rehydrates into a fresh AppState.
    store.update(h.visual_cx, |store, cx| {
        store.update_prefs(
            |p| p.theme_contrast = Some(ThemeContrastPreference::Strong),
            cx,
        );
    });

    assert_eq!(
        store.read_with(h.visual_cx, |s, _| s.preferences().theme_contrast),
        ThemeContrastPreference::Strong
    );

    let hydrated = h
        .runtime
        .rehydrate_state_for_test()
        .await
        .expect("hydrate state");

    let bridge = h.runtime.clone();
    let rehydrated_store = h.visual_cx.update(|window, cx| {
        cx.new(|cx| AppState::hydrate(bridge, hydrated, window.appearance(), cx))
    });

    assert_eq!(
        rehydrated_store.read_with(h.visual_cx, |s, _| s.preferences().theme_contrast),
        ThemeContrastPreference::Strong,
        "ThemeContrastPreference::Strong must survive store rehydration"
    );

    // 2. Creating a chat on a non-active workspace uses that workspace's default provider.
    let provider_ids: Vec<ProviderId> = store.read_with(h.visual_cx, |s, _| {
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

    let mut ws_a = h.add_workspace(ws_a_dir.path(), Some("Workspace A"));
    let mut ws_b = h.add_workspace(ws_b_dir.path(), Some("Workspace B"));
    ws_a.default_provider_id = Some(provider_a);
    ws_b.default_provider_id = Some(provider_b.clone());

    store.update(h.visual_cx, |store, cx| {
        store.update_workspace(ws_a.clone(), cx).expect("save ws A");
        store.update_workspace(ws_b.clone(), cx).expect("save ws B");
        store.select_workspace(&ws_a.id, cx);
    });

    let created_in_b = h.create_chat(&ws_b.id, None, Some("Inactive WS Chat"));
    assert_eq!(
        created_in_b.provider_id, provider_b,
        "non-active workspace + must inherit target workspace's default provider"
    );

    // 3. Shortcut recording intercepts already-bound global hotkeys without firing them.
    let initial_sidebar_open = store.read_with(h.visual_cx, |s, _| s.sidebar_open());
    let settings_dialog = h.open_settings_section(SettingsSection::Shortcuts);
    settings_dialog.update(h.visual_cx, |d, cx| {
        d.scroll_to_offset_y_for_test(px(260.0), cx);
    });
    h.park();
    h.click("shortcut-record:nav.quickSearch");

    let toggle_sidebar_keystroke = h.visual_cx.update(|_window, cx| {
        if cx.platform_info().os == OperatingSystem::Mac {
            "cmd-b"
        } else {
            "ctrl-b"
        }
    });
    h.visual_cx.simulate_keystrokes(toggle_sidebar_keystroke);
    h.park();

    assert_eq!(
        store.read_with(h.visual_cx, |s, _| s.sidebar_open()),
        initial_sidebar_open,
        "pressing global ToggleSidebar shortcut during recording must not toggle sidebar"
    );

    let recorded_quick_search = store.read_with(h.visual_cx, |s, _| {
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
    let mut h = AppTestHarness::new(cx);
    let store = h.store();
    let overlays = h.overlays();
    let settings_dialog = h.open_settings_section(SettingsSection::Shortcuts);
    let shortcuts_panel =
        settings_dialog.update(h.visual_cx, |d, cx| d.shortcuts_panel_for_test(cx));

    let dispatch_chord = |visual_cx: &mut VisualTestContext, spec: &str| {
        visual_cx.update(|window, cx| {
            let keystroke =
                Keystroke::parse_with_os(spec, cx.platform_info().os).expect("parse keystroke");
            window.dispatch_keystroke(keystroke, cx);
        });
        visual_cx.run_until_parked();
    };

    assert!(store.read_with(h.visual_cx, |s, _| s.sidebar_open()));
    assert!(
        !h.visual_cx
            .update(|_w, cx| cx.global::<ActiveShortcuts>().is_paused())
    );

    // 1. Pressing existing ToggleSidebar chord (secondary-b) while recording nav.quickSearch
    // records the chord instead of toggling the sidebar.
    settings_dialog.update(h.visual_cx, |d, cx| {
        d.scroll_to_offset_y_for_test(px(260.0), cx);
    });
    h.park();
    h.click("shortcut-record:nav.quickSearch");

    assert_eq!(
        shortcuts_panel.read_with(h.visual_cx, |p, _| p.recording_action_for_test()),
        Some(ACTION_NAV_QUICK_SEARCH)
    );
    assert!(
        h.visual_cx
            .update(|_w, cx| cx.global::<ActiveShortcuts>().is_paused())
    );

    dispatch_chord(h.visual_cx, "secondary-b");

    assert!(
        store.read_with(h.visual_cx, |s, _| s.sidebar_open()),
        "recording secondary-b must not trigger ToggleSidebar"
    );
    assert_eq!(
        shortcuts_panel.read_with(h.visual_cx, |p, _| p.recording_action_for_test()),
        None
    );
    assert!(
        !h.visual_cx
            .update(|_w, cx| cx.global::<ActiveShortcuts>().is_paused())
    );
    assert_eq!(
        store.read_with(h.visual_cx, |s, _| {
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
    h.click("shortcut-record:workspace.add");
    assert_eq!(
        shortcuts_panel.read_with(h.visual_cx, |p, _| p.recording_action_for_test()),
        Some(ACTION_WORKSPACE_ADD)
    );
    assert!(
        h.visual_cx
            .update(|_w, cx| cx.global::<ActiveShortcuts>().is_paused())
    );

    dispatch_chord(h.visual_cx, "secondary-,");

    assert!(
        overlays.read_with(h.visual_cx, |o, _| o.is_settings_open()),
        "recording secondary-, must not close the Settings dialog"
    );
    assert_eq!(
        store.read_with(h.visual_cx, |s, _| {
            s.preferences()
                .keybindings
                .get(ACTION_WORKSPACE_ADD)
                .cloned()
                .flatten()
        }),
        Some("secondary-,".to_string())
    );
    assert!(
        !h.visual_cx
            .update(|_w, cx| cx.global::<ActiveShortcuts>().is_paused())
    );

    // 3. Pressing Escape intercepts and cancels recording before Settings closes, resuming hotkeys.
    settings_dialog.update(h.visual_cx, |d, cx| {
        d.scroll_to_offset_y_for_test(px(0.0), cx);
    });
    h.park();
    h.click("shortcut-record:chat.new");
    assert!(
        h.visual_cx
            .update(|_w, cx| cx.global::<ActiveShortcuts>().is_paused())
    );

    h.visual_cx.simulate_keystrokes("escape");
    h.park();
    assert!(overlays.read_with(h.visual_cx, |o, _| o.is_settings_open()));
    assert_eq!(
        shortcuts_panel.read_with(h.visual_cx, |p, _| p.recording_action_for_test()),
        None
    );
    assert!(
        !h.visual_cx
            .update(|_w, cx| cx.global::<ActiveShortcuts>().is_paused())
    );

    // 4. Switching away from Shortcuts while recording stops recording and restores global hotkeys.
    h.click("shortcut-record:chat.new");
    assert!(
        h.visual_cx
            .update(|_w, cx| cx.global::<ActiveShortcuts>().is_paused())
    );

    h.click("settings-nav-item:General");
    assert_eq!(
        shortcuts_panel.read_with(h.visual_cx, |p, _| p.recording_action_for_test()),
        None
    );
    assert!(
        !h.visual_cx
            .update(|_w, cx| cx.global::<ActiveShortcuts>().is_paused())
    );

    // 5. After resetting bindings, global hotkeys fire normally again.
    store.update(h.visual_cx, |s, cx| {
        s.reset_all_keybindings(cx);
    });
    h.park();
    dispatch_chord(h.visual_cx, "secondary-b");
    assert!(
        !store.read_with(h.visual_cx, |s, _| s.sidebar_open()),
        "global ToggleSidebar shortcut must resume working after recording stops"
    );
}

#[gpui::test]
async fn desktop_consensus_shortcuts_zoom_tabs_focus_model_picker_archive_and_stop(
    cx: &mut TestAppContext,
) {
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

    let mut h = AppTestHarness::new(cx);
    let store = h.store();

    let (ws, chat_1) = h.create_workspace_and_chat(
        Path::new("/tmp/nmd-shortcuts-test"),
        Some("Shortcuts"),
        None,
        Some("First"),
    );
    let chat_2 = h.create_chat(&ws.id, None, Some("Second"));

    // Focus the MainView root (outside composer input).
    let root_focus = h
        .view
        .read_with(h.visual_cx, |main_view, cx| main_view.focus_handle(cx));
    h.visual_cx.update(|window, cx| {
        window.focus(&root_focus, cx);
    });
    h.park();

    let mod_prefix = if h
        .visual_cx
        .update(|_, cx| cx.platform_info().os == OperatingSystem::Mac)
    {
        "cmd"
    } else {
        "ctrl"
    };

    // 2. Font size zoom in / out / reset via shortcuts.
    let (init_chat_fs, init_tx_fs) = store.read_with(h.visual_cx, |s, _| {
        (
            s.preferences().font_size,
            s.preferences().transcript_font_size,
        )
    });

    h.visual_cx.simulate_keystrokes(&format!("{mod_prefix}-="));
    h.park();

    assert_eq!(
        store.read_with(h.visual_cx, |s, _| (
            s.preferences().font_size,
            s.preferences().transcript_font_size,
        )),
        (init_chat_fs + 1.0, init_tx_fs + 1.0)
    );

    h.visual_cx.simulate_keystrokes(&format!("{mod_prefix}--"));
    h.visual_cx.simulate_keystrokes(&format!("{mod_prefix}--"));
    h.park();

    assert_eq!(
        store.read_with(h.visual_cx, |s, _| (
            s.preferences().font_size,
            s.preferences().transcript_font_size,
        )),
        (init_chat_fs - 1.0, init_tx_fs - 1.0)
    );

    h.visual_cx.simulate_keystrokes(&format!("{mod_prefix}-0"));
    h.park();

    assert_eq!(
        store.read_with(h.visual_cx, |s, _| (
            s.preferences().font_size,
            s.preferences().transcript_font_size,
        )),
        (init_chat_fs, init_tx_fs)
    );

    // 3. Ctrl+Tab / Ctrl+Shift+Tab cycle workspace tabs.
    assert_eq!(
        store.read_with(h.visual_cx, |s, _| s.active_chat_id().cloned()),
        Some(chat_2.chat_id.clone())
    );
    h.visual_cx.simulate_keystrokes("ctrl-tab");
    h.park();
    assert_eq!(
        store.read_with(h.visual_cx, |s, _| s.active_chat_id().cloned()),
        Some(chat_1.chat_id.clone())
    );

    h.visual_cx.simulate_keystrokes("ctrl-shift-tab");
    h.park();
    assert_eq!(
        store.read_with(h.visual_cx, |s, _| s.active_chat_id().cloned()),
        Some(chat_2.chat_id.clone())
    );

    // 4. Ctrl/Cmd+L focuses the composer input when no message text is selected.
    h.visual_cx.update(|window, cx| {
        window.focus(&root_focus, cx);
    });
    h.park();
    let composer_focus = h.view.read_with(h.visual_cx, |v, cx| {
        v.workspace_view().read(cx).composer_focus_handle(cx)
    });
    assert!(
        !h.visual_cx
            .update(|window, _| composer_focus.is_focused(window))
    );

    h.visual_cx.simulate_keystrokes(&format!("{mod_prefix}-l"));
    h.park();

    assert!(
        h.visual_cx
            .update(|window, _| composer_focus.is_focused(window)),
        "secondary-l must focus the composer input"
    );

    // 5. Ctrl/Cmd+Shift+M toggles the model options picker when model options exist.
    let composer = h.composer();

    let model_slots = ViewSlots {
        phase: ChatPhase::Ready,
        config_options: vec![select_config_option(
            "model",
            "Model",
            "sonnet",
            &[("sonnet", "Claude Sonnet"), ("opus", "Claude Opus")],
        )],
        ..ViewSlots::default()
    };

    composer.update(h.visual_cx, |c, cx| {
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

    h.park();
    assert!(!composer.read_with(h.visual_cx, |c, cx| c.model_picker().read(cx).is_open()));
    h.visual_cx
        .simulate_keystrokes(&format!("{mod_prefix}-shift-m"));
    h.park();
    assert!(
        composer.read_with(h.visual_cx, |c, cx| c.model_picker().read(cx).is_open()),
        "secondary-shift-m must open the model picker"
    );

    h.visual_cx
        .simulate_keystrokes(&format!("{mod_prefix}-shift-m"));
    h.park();
    assert!(
        !composer.read_with(h.visual_cx, |c, cx| c.model_picker().read(cx).is_open()),
        "pressing secondary-shift-m again must close the model picker"
    );

    // 6. Global Escape when focused outside composer closes FindBar first before stopping.
    h.visual_cx.update(|window, cx| {
        window.focus(&root_focus, cx);
    });
    h.park();

    h.visual_cx.simulate_keystrokes(&format!("{mod_prefix}-f"));
    h.park();

    let chat_pane = h.active_chat_view();
    assert!(chat_pane.read_with(h.visual_cx, |p, _| p.is_find_open()));
    h.visual_cx.update(|window, cx| {
        window.focus(&root_focus, cx);
    });
    h.park();

    h.visual_cx.simulate_keystrokes("escape");
    h.park();
    assert!(
        !chat_pane.read_with(h.visual_cx, |p, _| p.is_find_open()),
        "global Escape should close an open FindBar first"
    );

    // 7. Ctrl/Cmd+Shift+A ignores an empty chat and archives once it has content.
    h.visual_cx
        .simulate_keystrokes(&format!("{mod_prefix}-shift-a"));
    h.park();

    store.read_with(h.visual_cx, |s, _| {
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

    store.update(h.visual_cx, |store, cx| {
        store.sync_chat_updated_at(&chat_2.chat_id, now_ms(), cx);
    });
    h.park();

    h.visual_cx
        .simulate_keystrokes(&format!("{mod_prefix}-shift-a"));
    h.park();

    store.read_with(h.visual_cx, |s, _| {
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
    let project_dir = TempDir::new().expect("project dir");

    let state = Arc::new(ScriptedSubagentState {
        events_tx: Mutex::new(None),
        turn_release: Mutex::new(None),
        stopped_subagents: Mutex::new(Vec::new()),
    });
    let state_for_factory = Arc::clone(&state);

    let mut h = AppTestHarness::builder()
        .raw()
        .with_factory(simple_client_factory(move |tx| {
            *state_for_factory.events_tx.lock() = Some(tx);
            ScriptedSubagentClient {
                state: Arc::clone(&state_for_factory),
            }
        }))
        .mount_ready(cx)
        .await;

    h.create_workspace_and_chat(
        project_dir.path(),
        Some("SubagentFindRepo"),
        None,
        Some("Subagent Find Test"),
    );

    h.submit_prompt("Inspect subagent transcript");
    assert!(
        pump_until(h.visual_cx, |_| state.events_tx.lock().is_some()).await,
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

    h.wait_visible("subagent-card:provisional:find-1").await;
    h.click_no_park("subagent-card-open:provisional:find-1");
    h.wait_visible("subagent-sheet-drawer").await;

    tx.send(ClientEvent::subagent_transcript(
        SubagentId::from("provisional:find-1"),
        None,
        TranscriptEvent::AssistantTextDelta("Subagent searchable token alpha-99".to_string()),
    ))
    .expect("send subagent transcript delta");

    assert!(
        pump_until(h.visual_cx, |vcx| {
            h.view.read_with(vcx, |v, cx| {
                v.workspace_view()
                    .read(cx)
                    .subagent_sheet()
                    .is_some_and(|sheet| sheet.read(cx).chat_view().read(cx).row_count() > 0)
            })
        })
        .await,
        "SubagentSheet must render transcript rows before find"
    );

    let main_chat_view = h.active_chat_view();

    let subagent_chat_view = h.view.read_with(h.visual_cx, |v, cx| {
        v.workspace_view()
            .read(cx)
            .subagent_sheet()
            .expect("open subagent sheet")
            .read(cx)
            .chat_view()
            .clone()
    });

    let mod_prefix = h.visual_cx.update(|_w, cx| {
        if cx.platform_info().os == OperatingSystem::Mac {
            "cmd"
        } else {
            "ctrl"
        }
    });

    h.visual_cx.simulate_keystrokes(&format!("{mod_prefix}-f"));
    h.park();
    assert!(
        subagent_chat_view.read_with(h.visual_cx, |p, _| p.is_find_open()),
        "FindInChat while SubagentSheet is open must open the SubagentSheet FindBar"
    );
    assert!(
        !main_chat_view.read_with(h.visual_cx, |p, _| p.is_find_open()),
        "FindInChat while SubagentSheet is open must not open the main chat FindBar"
    );

    // First Escape closes only the SubagentSheet FindBar while keeping the sheet open.
    h.visual_cx.simulate_keystrokes("escape");
    h.park();

    assert!(
        !subagent_chat_view.read_with(h.visual_cx, |p, _| p.is_find_open()),
        "first Escape must close the SubagentSheet FindBar"
    );
    assert!(
        h.view.read_with(h.visual_cx, |v, cx| v
            .workspace_view()
            .read(cx)
            .subagent_sheet()
            .is_some()),
        "first Escape must keep SubagentSheet open after closing its FindBar"
    );

    // Second Escape closes the SubagentSheet itself.
    h.visual_cx.simulate_keystrokes("escape");
    h.park();

    assert!(
        h.view.read_with(h.visual_cx, |v, cx| v
            .workspace_view()
            .read(cx)
            .subagent_sheet()
            .is_none()),
        "second Escape must close SubagentSheet once FindBar is closed"
    );
}
