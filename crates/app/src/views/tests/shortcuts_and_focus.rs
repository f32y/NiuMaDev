use std::time::Duration;

use gpui::{Keystroke, TestAppContext, VisualTestContext};
use nmd_protocol::fixtures::{assistant_msg_at, user_msg_at};
use nmd_protocol::provider::ProviderType;
use nmd_storage::records::ChatRecord;

use super::super::test_support::{
    AppTestHarness, pump_until, test_chat_record, test_workspace_config,
};
use crate::shortcuts::{
    ACTION_NAV_QUICK_SEARCH, ACTION_WORKSPACE_ADD, ActiveShortcuts, FindInChat,
};
use crate::views::settings_dialog::SettingsSection;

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
                .read_with(vcx, |ws, _| ws.active_chat_pane())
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
