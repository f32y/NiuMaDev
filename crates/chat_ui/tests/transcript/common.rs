use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext, WindowAppearance};
use nmd_base::id::{ChatId, ToolCallId, TranscriptItemId};
use nmd_chat_ui::ChatView;
use nmd_i18n::ResolvedLocale;
use nmd_protocol::chat::{
    AssistantMessageItem, HtmlRenderRef, ThoughtItem, ToolCallItem, ToolCallStatus, ToolCallType,
    ToolDiff, ToolLocation, TranscriptItem, TurnOutcome, TurnStatusItem, UserMessageItem,
};
use nmd_protocol::state::ChatWidthPreference;

pub(super) fn user_item(id: &str, turn: u32, text: &str, ts: u64) -> TranscriptItem {
    TranscriptItem::UserMessage(Box::new(UserMessageItem {
        id: TranscriptItemId::from(id),
        turn,
        text: text.to_string(),
        attachments: Vec::new(),
        references: None,
        created_at_ms: ts,
    }))
}

pub(super) fn assistant_item(
    id: &str,
    turn: u32,
    text: &str,
    streaming: bool,
    ts: u64,
) -> TranscriptItem {
    TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
        id: TranscriptItemId::from(id),
        turn,
        text: text.to_string(),
        images: None,
        async_questions: None,
        streaming,
        created_at_ms: ts,
    }))
}

pub(super) fn thought_item(
    id: &str,
    turn: u32,
    text: &str,
    streaming: bool,
    ts: u64,
) -> TranscriptItem {
    TranscriptItem::Thought(Box::new(ThoughtItem {
        id: TranscriptItemId::from(id),
        turn,
        text: text.to_string(),
        streaming,
        created_at_ms: ts,
    }))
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
    TranscriptItem::ToolCall(Box::new(ToolCallItem {
        id: TranscriptItemId::from(id),
        turn,
        tool_call_id: ToolCallId::from(format!("tc-{id}")),
        name: title.to_string(),
        title: title.to_string(),
        tool_type: ty,
        status,
        locations: vec![ToolLocation {
            path: "src/main.rs".to_string(),
            line: Some(12),
        }],
        diffs,
        images: None,
        html_render: None,
        input_text: None,
        output_text: Some("ok\n".to_string()),
        exit_code: Some(0),
        created_at_ms: ts,
    }))
}

pub(super) fn turn_status_span(
    id: &str,
    turn: u32,
    status: TurnOutcome,
    started_at_ms: u64,
    ended_at_ms: u64,
) -> TranscriptItem {
    TranscriptItem::TurnStatus(Box::new(TurnStatusItem {
        id: TranscriptItemId::from(id),
        turn,
        status,
        started_at_ms,
        ended_at_ms,
        duration_ms: ended_at_ms.saturating_sub(started_at_ms),
        plan: None,
        created_at_ms: ended_at_ms,
    }))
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
    TranscriptItem::TurnStatus(Box::new(TurnStatusItem {
        id: TranscriptItemId::from(id),
        turn,
        status,
        started_at_ms: ts.saturating_sub(1_000),
        ended_at_ms: ts,
        duration_ms: 1_000,
        plan: None,
        created_at_ms: ts,
    }))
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
    TranscriptItem::ToolCall(Box::new(ToolCallItem {
        id: TranscriptItemId::from(id),
        turn,
        tool_call_id: ToolCallId::from(format!("tc-{id}")),
        name: name.to_string(),
        title: name.to_string(),
        tool_type: ToolCallType::Other,
        status,
        locations: Vec::new(),
        diffs: None,
        images: None,
        html_render,
        input_text: None,
        output_text,
        exit_code: Some(0),
        created_at_ms: ts,
    }))
}
