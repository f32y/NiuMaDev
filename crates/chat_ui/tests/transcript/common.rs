pub(super) use nmd_protocol::fixtures::TINY_PNG;

use std::io::Cursor;

use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext, WindowAppearance};
use image::{DynamicImage, ImageFormat, Rgba, RgbaImage};
use nmd_base::id::ChatId;
use nmd_chat_ui::ChatView;
use nmd_i18n::ResolvedLocale;
use nmd_protocol::chat::{
    HtmlRenderRef, ToolCallStatus, ToolCallType, ToolDiff, TranscriptItem, TurnOutcome,
};
use nmd_protocol::fixtures::{
    assistant_msg_at, html_tool_call_at, thought_msg_at, tool_call_at,
    turn_status_span as protocol_turn_status_span, user_msg_at,
};
use nmd_protocol::state::ChatWidthPreference;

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
        nmd_i18n::UiLocale::init(cx, ResolvedLocale::En);
    });
}

pub(super) fn mount_chat_view<'a>(
    cx: &'a mut TestAppContext,
    chat_id_str: &str,
    workspace_name: &str,
) -> (ChatId, Entity<ChatView>, &'a mut VisualTestContext) {
    init_chat_ui_test(cx);
    let chat_id = ChatId::from(chat_id_str);
    let cid = chat_id.clone();
    let ws = workspace_name.to_string();
    let (pane, visual_cx) = cx.add_window_view(move |_window, cx| {
        ChatView::new(cid, ws, ChatWidthPreference::Comfortable, cx)
    });

    (chat_id, pane, visual_cx)
}

pub(super) fn click_debug(visual_cx: &mut VisualTestContext, selector: &'static str) {
    let bounds = visual_cx
        .debug_bounds(selector)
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
