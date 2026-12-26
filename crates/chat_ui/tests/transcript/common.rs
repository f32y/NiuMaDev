pub(super) use nmd_protocol::fixtures::TINY_PNG;

use std::collections::HashSet;
use std::io::Cursor;
use std::sync::LazyLock;
use std::time::Duration;

use gpui::{
    Bounds, Context, Entity, Modifiers, Pixels, TestAppContext, VisualTestContext, WindowAppearance,
};
use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};
use nmd_base::id::ChatId;
use nmd_chat_ui::{ChatView, ChatViewEvent};
use nmd_i18n::{ResolvedLocale, UiLocale};
use nmd_protocol::chat::{
    ChatPatch, ChatPhase, ChatSnapshot, HtmlRenderRef, ToolCallStatus, ToolCallType, ToolDiff,
    TranscriptItem, TurnOutcome, ViewCursor, ViewOp, ViewSlots,
};
use nmd_protocol::fixtures::{
    assistant_msg_at, html_tool_call_at, thought_msg_at, tool_call_at,
    turn_status_span as protocol_turn_status_span, user_msg_at,
};
use nmd_protocol::state::ChatWidthPreference;
use parking_lot::Mutex;

static SELECTOR_INTERN: LazyLock<Mutex<HashSet<&'static str>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

pub(super) fn selector_str(selector: &str) -> &'static str {
    let mut intern = SELECTOR_INTERN.lock();

    if let Some(&existing) = intern.get(selector) {
        return existing;
    }

    let leaked: &'static str = Box::leak(selector.to_owned().into_boxed_str());
    intern.insert(leaked);

    leaked
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ChatPatchSummary {
    pub(super) items_changed: bool,
    pub(super) phase_changed: bool,
    pub(super) composer_slots_changed: bool,
}

pub(super) struct ChatViewHarness<'a> {
    pub(super) chat_id: ChatId,
    pub(super) pane: Entity<ChatView>,
    pub(super) visual_cx: &'a mut VisualTestContext,
    pub(super) next_rev: u64,
}

impl<'a> ChatViewHarness<'a> {
    pub(super) fn mount(cx: &'a mut TestAppContext, chat_id: &str, workspace_name: &str) -> Self {
        Self::mount_with_width(
            cx,
            chat_id,
            workspace_name,
            ChatWidthPreference::Comfortable,
        )
    }

    pub(super) fn mount_with_width(
        cx: &'a mut TestAppContext,
        chat_id: &str,
        workspace_name: &str,
        width: ChatWidthPreference,
    ) -> Self {
        init_chat_ui_test(cx);
        let chat_id = ChatId::from(chat_id);
        let cid = chat_id.clone();
        let ws = workspace_name.to_string();
        let (pane, visual_cx) =
            cx.add_window_view(move |_window, cx| ChatView::new(cid, ws, width, cx));

        Self {
            chat_id,
            pane,
            visual_cx,
            next_rev: 1,
        }
    }

    pub(super) fn read<R>(&self, f: impl FnOnce(&ChatView) -> R) -> R {
        self.pane.read_with(self.visual_cx, |pane, _| f(pane))
    }

    pub(super) fn update<R>(
        &mut self,
        f: impl FnOnce(&mut ChatView, &mut Context<ChatView>) -> R,
    ) -> R {
        self.pane.update(self.visual_cx, f)
    }

    pub(super) fn subscribe(&mut self, mut on_event: impl FnMut(&ChatViewEvent) + 'static) {
        let pane = self.pane.clone();

        self.visual_cx.update(|_window, cx| {
            cx.subscribe(&pane, move |_pane, event: &ChatViewEvent, _cx| {
                on_event(event);
            })
            .detach();
        });
    }

    pub(super) fn apply_items(&mut self, items: Vec<TranscriptItem>, phase: ChatPhase) {
        self.apply_items_with_slots(
            items,
            ViewSlots {
                phase,
                ..ViewSlots::default()
            },
        );
    }

    pub(super) fn apply_items_with_slots(&mut self, items: Vec<TranscriptItem>, slots: ViewSlots) {
        let len = items.len();

        self.apply_snapshot(ChatSnapshot {
            chat_id: self.chat_id.clone(),
            cursor: ViewCursor {
                revision: 1,
                start_index: 0,
                end_index: len,
                total_items: len,
            },
            items,
            slots,
        });
    }

    pub(super) fn apply_snapshot(&mut self, snapshot: ChatSnapshot) {
        self.next_rev = snapshot.cursor.revision + 1;

        self.pane.update(self.visual_cx, |pane, cx| {
            pane.apply_snapshot(snapshot, cx);
        });

        self.visual_cx.run_until_parked();
    }

    pub(super) fn apply_ops(&mut self, ops: Vec<ViewOp>) -> ChatPatchSummary {
        let to_revision = self.next_rev;
        let from_revision = to_revision.saturating_sub(1);
        self.next_rev += 1;
        let chat_id = self.chat_id.clone();

        let summary = self.pane.update(self.visual_cx, |pane, cx| {
            pane.apply_patches_batch(
                &[ChatPatch {
                    chat_id,
                    from_revision,
                    to_revision,
                    ops,
                }],
                cx,
            )
        });

        self.visual_cx.run_until_parked();

        ChatPatchSummary {
            items_changed: summary.items_changed,
            phase_changed: summary.phase_changed,
            composer_slots_changed: summary.composer_slots_changed,
        }
    }

    pub(super) fn advance_frames(&mut self, count: usize, step_ms: u64) {
        advance_frames(self.visual_cx, count, step_ms);
    }

    pub(super) fn settle_collapse(&mut self) {
        self.advance_frames(8, 45);
    }

    pub(super) fn bounds(&mut self, selector: &str) -> Option<Bounds<Pixels>> {
        self.visual_cx.debug_bounds(selector_str(selector))
    }

    pub(super) fn click(&mut self, selector: &str) {
        click_debug(self.visual_cx, selector);
    }

    pub(super) async fn wait_until(
        &mut self,
        max_iters: usize,
        step_ms: u64,
        pred: impl FnMut(&mut VisualTestContext) -> bool,
    ) -> bool {
        wait_until(self.visual_cx, max_iters, step_ms, pred).await
    }
}

pub(super) fn advance_frames(visual_cx: &mut VisualTestContext, count: usize, step_ms: u64) {
    let step = Duration::from_millis(step_ms);

    for _ in 0..count {
        if step_ms > 0 {
            visual_cx.background_executor.advance_clock(step);
        }

        let _ = visual_cx.update(|window, cx| window.simulate_next_frame(cx));
        visual_cx.run_until_parked();
    }
}

pub(super) async fn wait_until(
    visual_cx: &mut VisualTestContext,
    max_iters: usize,
    step_ms: u64,
    mut pred: impl FnMut(&mut VisualTestContext) -> bool,
) -> bool {
    let step = Duration::from_millis(step_ms);

    for _ in 0..max_iters {
        visual_cx.run_until_parked();

        if pred(visual_cx) {
            return true;
        }

        visual_cx.background_executor.timer(step).await;
    }

    visual_cx.run_until_parked();

    pred(visual_cx)
}

pub(super) fn make_png(w: u32, h: u32) -> Vec<u8> {
    let img = RgbaImage::from_pixel(w, h, Rgba([60, 140, 220, 255]));
    let mut out = Cursor::new(Vec::new());
    DynamicImage::ImageRgba8(img)
        .write_to(&mut out, ImageFormat::Png)
        .expect("encode png");
    out.into_inner()
}

pub(super) fn user_item(id: &str, turn: u32, text: &str, ts: u64) -> TranscriptItem {
    user_msg_at(id, turn, text, ts)
}

pub(super) fn assistant_item(
    id: &str,
    turn: u32,
    text: &str,
    streaming: bool,
    ts: u64,
) -> TranscriptItem {
    assistant_msg_at(id, turn, text, streaming, ts)
}

pub(super) fn thought_item(
    id: &str,
    turn: u32,
    text: &str,
    streaming: bool,
    ts: u64,
) -> TranscriptItem {
    thought_msg_at(id, turn, text, streaming, ts)
}

pub(super) fn tool_item(
    id: &str,
    turn: u32,
    ty: ToolCallType,
    status: ToolCallStatus,
    title: &str,
    diffs: Option<Vec<ToolDiff>>,
    ts: u64,
) -> TranscriptItem {
    tool_call_at(id, turn, ty, status, title, diffs, ts)
}

pub(super) fn turn_status_span(
    id: &str,
    turn: u32,
    status: TurnOutcome,
    started_at_ms: u64,
    ended_at_ms: u64,
) -> TranscriptItem {
    protocol_turn_status_span(id, turn, status, started_at_ms, ended_at_ms, None)
}

pub(super) fn init_chat_ui_test(cx: &mut TestAppContext) {
    cx.update(|cx| {
        nmd_ui::init(cx, WindowAppearance::Light);
        UiLocale::init(cx, ResolvedLocale::En);
    });
}

pub(super) fn click_debug(visual_cx: &mut VisualTestContext, selector: &str) {
    let bounds = visual_cx
        .debug_bounds(selector_str(selector))
        .unwrap_or_else(|| panic!("expected debug selector `{selector}` to be rendered"));
    visual_cx.simulate_click(bounds.center(), Modifiers::none());
    visual_cx.run_until_parked();
}

pub(super) fn turn_status_item(
    id: &str,
    turn: u32,
    status: TurnOutcome,
    ts: u64,
) -> TranscriptItem {
    protocol_turn_status_span(id, turn, status, ts.saturating_sub(1_000), ts, None)
}

pub(super) fn html_tool_item(
    id: &str,
    turn: u32,
    status: ToolCallStatus,
    name: &str,
    html_render: Option<HtmlRenderRef>,
    output_text: Option<String>,
    ts: u64,
) -> TranscriptItem {
    html_tool_call_at(id, turn, status, name, html_render, output_text, ts)
}
