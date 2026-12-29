use std::path::Path;

use gpui::{TestAppContext, VisualTestContext};
use nmd_base::id::TranscriptItemId;
use nmd_protocol::chat::{ChatPatch, ChatPhase, ViewOp};
use nmd_protocol::fixtures::{ChatSnapshotBuilder, assistant_msg_at, user_msg_at};
use nmd_storage::preferences::AppPreferencesPatch;

use super::super::test_support::{AppTestHarness, debug_bounds_of};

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
async fn sidebar_hides_bots_section_by_default_and_toggles_with_preference(
    cx: &mut TestAppContext,
) {
    let mut h = AppTestHarness::new(cx);
    h.park();

    assert!(
        debug_bounds_of(h.visual_cx, "sidebar-bots-header").is_none(),
        "Bots section must be hidden in the sidebar while bots_enabled is false"
    );

    h.store().update(h.visual_cx, |store, cx| {
        store.patch_preferences(
            AppPreferencesPatch {
                bots_enabled: Some(true),
                ..AppPreferencesPatch::default()
            },
            cx,
        );
    });

    h.park();

    assert!(
        debug_bounds_of(h.visual_cx, "sidebar-bots-header").is_some(),
        "Bots section must appear in the sidebar once bots_enabled is enabled"
    );

    h.store().update(h.visual_cx, |store, cx| {
        store.patch_preferences(
            AppPreferencesPatch {
                bots_enabled: Some(false),
                ..AppPreferencesPatch::default()
            },
            cx,
        );
    });

    h.park();

    assert!(
        debug_bounds_of(h.visual_cx, "sidebar-bots-header").is_none(),
        "Bots section must disappear again when bots_enabled is turned off"
    );
}
