//! Shared test fixture builders for protocol transcripts, snapshots, and config options.

use std::sync::Arc;

use nmd_base::id::{ChatId, ToolCallId, TranscriptItemId};

use crate::chat::{
    AssistantMessageItem, BlobRef, ChatConfigOption, ChatPhase, ChatSnapshot, ConfigSelectOption,
    HtmlRenderRef, PermissionOption, PermissionOptionType, PermissionPrompt, PlanStep,
    QuestionField, QuestionFieldType, QuestionOption, QuestionPrompt, QuestionPromptDeliveryMode,
    QuestionPromptSource, ThoughtItem, ToolCallItem, ToolCallStatus, ToolCallType, ToolDiff,
    ToolLocation, TranscriptItem, TurnOutcome, TurnStatusItem, UrlPrompt, UserMessageItem,
    ViewCursor, ViewSlots,
};

/// Minimal valid 1x1 transparent PNG shared across attachment, blob, and image pipeline tests.
pub const TINY_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
    0x42, 0x60, 0x82,
];

pub fn user_msg(
    id: impl Into<TranscriptItemId>,
    turn: u32,
    text: impl Into<String>,
) -> TranscriptItem {
    user_msg_at(id, turn, text, u64::from(turn) * 1_000)
}

pub fn user_msg_at(
    id: impl Into<TranscriptItemId>,
    turn: u32,
    text: impl Into<String>,
    created_at_ms: u64,
) -> TranscriptItem {
    TranscriptItem::UserMessage(Box::new(UserMessageItem {
        id: id.into(),
        turn,
        text: text.into(),
        text_bytes: None,
        text_omitted: false,
        attachments: Vec::new(),
        references: None,
        async_question_replies: None,
        created_at_ms,
    }))
}

pub fn assistant_msg(
    id: impl Into<TranscriptItemId>,
    turn: u32,
    text: impl Into<String>,
) -> TranscriptItem {
    assistant_msg_at(id, turn, text, false, u64::from(turn) * 1_000 + 100)
}

pub fn assistant_msg_at(
    id: impl Into<TranscriptItemId>,
    turn: u32,
    text: impl Into<String>,
    streaming: bool,
    created_at_ms: u64,
) -> TranscriptItem {
    TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
        id: id.into(),
        turn,
        text: text.into(),
        text_bytes: None,
        text_omitted: false,
        images: None,
        async_questions: None,
        streaming,
        created_at_ms,
    }))
}

pub fn thought_msg(
    id: impl Into<TranscriptItemId>,
    turn: u32,
    text: impl Into<String>,
) -> TranscriptItem {
    thought_msg_at(id, turn, text, false, u64::from(turn) * 1_000 + 50)
}

pub fn thought_msg_at(
    id: impl Into<TranscriptItemId>,
    turn: u32,
    text: impl Into<String>,
    streaming: bool,
    created_at_ms: u64,
) -> TranscriptItem {
    TranscriptItem::Thought(Box::new(ThoughtItem {
        id: id.into(),
        turn,
        text: text.into(),
        text_bytes: None,
        text_omitted: false,
        streaming,
        created_at_ms,
    }))
}

pub fn tool_call(
    id: impl Into<TranscriptItemId>,
    turn: u32,
    name: impl Into<String>,
    status: ToolCallStatus,
) -> TranscriptItem {
    let id = id.into();
    let name = name.into();

    TranscriptItem::ToolCall(Arc::new(ToolCallItem {
        tool_call_id: ToolCallId::from(id.as_str()),
        id,
        turn,
        title: name.clone(),
        name,
        tool_type: ToolCallType::Other,
        status,
        locations: Vec::new(),
        diffs: None,
        images: None,
        html_render: None,
        input_text: None,
        input_bytes: None,
        input_omitted: false,
        output_text: None,
        output_bytes: None,
        output_omitted: false,
        exit_code: None,
        input_summary: None,
        local_image_paths: None,
        mcp_target: None,
        is_internal_progress: false,
        focus_label: None,
        created_at_ms: u64::from(turn) * 1_000 + 75,
    }))
}

pub fn tool_call_at(
    id: &str,
    turn: u32,
    tool_type: ToolCallType,
    status: ToolCallStatus,
    title: &str,
    diffs: Option<Vec<ToolDiff>>,
    created_at_ms: u64,
) -> TranscriptItem {
    TranscriptItem::ToolCall(Arc::new(ToolCallItem {
        id: TranscriptItemId::from(id),
        turn,
        tool_call_id: ToolCallId::from(format!("tc-{id}")),
        name: title.to_string(),
        title: title.to_string(),
        tool_type,
        status,
        locations: vec![ToolLocation {
            path: "src/main.rs".to_string(),
            line: Some(12),
        }],
        diffs,
        images: None,
        html_render: None,
        input_text: None,
        input_bytes: None,
        input_omitted: false,
        output_text: Some(Arc::from("ok\n")),
        output_bytes: None,
        output_omitted: false,
        exit_code: Some(0),
        input_summary: None,
        local_image_paths: None,
        mcp_target: None,
        is_internal_progress: false,
        focus_label: None,
        created_at_ms,
    }))
}

pub fn html_tool_call_at(
    id: &str,
    turn: u32,
    status: ToolCallStatus,
    name: &str,
    html_render: Option<HtmlRenderRef>,
    output_text: Option<String>,
    created_at_ms: u64,
) -> TranscriptItem {
    TranscriptItem::ToolCall(Arc::new(ToolCallItem {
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
        input_bytes: None,
        input_omitted: false,
        output_text: output_text.map(Arc::from),
        output_bytes: None,
        output_omitted: false,
        exit_code: Some(0),
        input_summary: None,
        local_image_paths: None,
        mcp_target: None,
        is_internal_progress: false,
        focus_label: None,
        created_at_ms,
    }))
}

pub fn turn_status(
    id: impl Into<TranscriptItemId>,
    turn: u32,
    status: TurnOutcome,
) -> TranscriptItem {
    let started_at_ms = u64::from(turn) * 1_000;
    turn_status_span(id, turn, status, started_at_ms, started_at_ms + 500, None)
}

pub fn turn_status_span(
    id: impl Into<TranscriptItemId>,
    turn: u32,
    status: TurnOutcome,
    started_at_ms: u64,
    ended_at_ms: u64,
    plan: Option<Vec<PlanStep>>,
) -> TranscriptItem {
    TranscriptItem::TurnStatus(Box::new(TurnStatusItem {
        id: id.into(),
        turn,
        status,
        started_at_ms,
        ended_at_ms,
        duration_ms: ended_at_ms.saturating_sub(started_at_ms),
        plan,
        created_at_ms: ended_at_ms,
    }))
}

pub fn select_config_option(
    id: impl Into<String>,
    name: impl Into<String>,
    current_value: impl Into<String>,
    values: &[(&str, &str)],
) -> ChatConfigOption {
    ChatConfigOption::select(
        id,
        name,
        current_value,
        values
            .iter()
            .map(|(value, label)| ConfigSelectOption::new(*value, *label))
            .collect(),
    )
}

/// Fluent builder for test [`ChatSnapshot`] values.
pub struct ChatSnapshotBuilder {
    snapshot: ChatSnapshot,
}

impl ChatSnapshotBuilder {
    pub fn new(chat_id: impl Into<ChatId>) -> Self {
        Self {
            snapshot: ChatSnapshot {
                chat_id: chat_id.into(),
                cursor: ViewCursor::default(),
                items: Vec::new(),
                slots: ViewSlots::default(),
            },
        }
    }

    pub fn items(mut self, items: Vec<TranscriptItem>) -> Self {
        let len = items.len();
        self.snapshot.items = items;
        self.snapshot.cursor.start_index = 0;
        self.snapshot.cursor.end_index = len;
        self.snapshot.cursor.total_items = len;
        self
    }

    pub fn revision(mut self, revision: u64) -> Self {
        self.snapshot.cursor.revision = revision;
        self
    }

    pub fn phase(mut self, phase: ChatPhase) -> Self {
        self.snapshot.slots.phase = phase;
        self
    }

    pub fn title(mut self, title: impl Into<String>) -> Self {
        self.snapshot.slots.title = title.into();
        self
    }

    pub fn slots(mut self, mutate: impl FnOnce(&mut ViewSlots)) -> Self {
        mutate(&mut self.snapshot.slots);
        self
    }

    pub fn build(self) -> ChatSnapshot {
        self.snapshot
    }
}

pub fn chat_snapshot(chat_id: impl Into<ChatId>, items: Vec<TranscriptItem>) -> ChatSnapshot {
    ChatSnapshotBuilder::new(chat_id).items(items).build()
}

pub fn set_item_timestamp(item: &mut TranscriptItem, created_at_ms: u64) {
    match item {
        TranscriptItem::UserMessage(i) => i.created_at_ms = created_at_ms,
        TranscriptItem::AssistantMessage(i) => i.created_at_ms = created_at_ms,
        TranscriptItem::Thought(i) => i.created_at_ms = created_at_ms,
        TranscriptItem::ToolCall(i) => Arc::make_mut(i).created_at_ms = created_at_ms,
        TranscriptItem::QuestionAnswer(i) => i.created_at_ms = created_at_ms,
        TranscriptItem::Notice(i) => i.created_at_ms = created_at_ms,
        TranscriptItem::TurnStatus(i) => i.created_at_ms = created_at_ms,
        TranscriptItem::Subagent(i) => i.created_at_ms = created_at_ms,
        TranscriptItem::BackgroundTask(i) => i.created_at_ms = created_at_ms,
        TranscriptItem::Artifact(i) => i.created_at_ms = created_at_ms,
    }
}

pub fn user_msg_with_attachments(
    id: impl Into<TranscriptItemId>,
    turn: u32,
    text: impl Into<String>,
    attachments: Vec<BlobRef>,
) -> TranscriptItem {
    TranscriptItem::UserMessage(Box::new(UserMessageItem {
        id: id.into(),
        turn,
        text: text.into(),
        text_bytes: None,
        text_omitted: false,
        attachments,
        references: None,
        async_question_replies: None,
        created_at_ms: u64::from(turn) * 1_000,
    }))
}

pub fn assistant_msg_with_images(
    id: impl Into<TranscriptItemId>,
    turn: u32,
    text: impl Into<String>,
    images: Option<Vec<BlobRef>>,
    streaming: bool,
) -> TranscriptItem {
    TranscriptItem::AssistantMessage(Box::new(AssistantMessageItem {
        id: id.into(),
        turn,
        text: text.into(),
        text_bytes: None,
        text_omitted: false,
        images,
        async_questions: None,
        streaming,
        created_at_ms: u64::from(turn) * 1_000 + 100,
    }))
}

pub fn question_option(id: &str, label: &str) -> QuestionOption {
    QuestionOption {
        id: id.to_string(),
        label: label.to_string(),
        description: None,
        recommended: None,
    }
}

pub fn question_field_single(
    id: &str,
    prompt: &str,
    options: Vec<QuestionOption>,
) -> QuestionField {
    QuestionField {
        id: id.to_string(),
        header: None,
        prompt: prompt.to_string(),
        input_type: QuestionFieldType::SingleSelect,
        options,
        required: true,
        allow_other: false,
        other_field_id: None,
        other_placeholder: None,
        default_value: None,
        min_length: None,
        min_items: None,
        max_items: None,
    }
}

pub fn question_field_multi(id: &str, prompt: &str, options: Vec<QuestionOption>) -> QuestionField {
    QuestionField {
        input_type: QuestionFieldType::MultiSelect,
        ..question_field_single(id, prompt, options)
    }
}

pub fn question_field_text(id: &str, prompt: &str, required: bool) -> QuestionField {
    QuestionField {
        input_type: QuestionFieldType::Text,
        required,
        ..question_field_single(id, prompt, Vec::new())
    }
}

pub fn question_prompt(
    request_id: &str,
    source: QuestionPromptSource,
    questions: Vec<QuestionField>,
) -> QuestionPrompt {
    QuestionPrompt {
        question_request_id: request_id.to_string(),
        source,
        delivery_mode: QuestionPromptDeliveryMode::Blocking,
        source_message_id: None,
        tool_call_id: None,
        message: None,
        questions,
        subagent_id: None,
        subagent_label: None,
    }
}

pub fn permission_prompt(
    request_id: &str,
    tool_call_id: &str,
    title: &str,
    raw_input_preview: Option<&str>,
) -> PermissionPrompt {
    PermissionPrompt {
        permission_request_id: request_id.to_string(),
        tool_call_id: ToolCallId::from(tool_call_id),
        title: title.to_string(),
        tool_type: ToolCallType::Execute,
        is_question: false,
        raw_input_preview: raw_input_preview.map(str::to_string),
        options: vec![
            PermissionOption {
                option_id: "allow_once".to_string(),
                name: "Allow once".to_string(),
                option_type: PermissionOptionType::AllowOnce,
                warning: None,
            },
            PermissionOption {
                option_id: "reject_once".to_string(),
                name: "Deny".to_string(),
                option_type: PermissionOptionType::RejectOnce,
                warning: None,
            },
        ],
        subagent_id: None,
        subagent_label: None,
        mcp_target: None,
    }
}

pub fn url_prompt(request_id: &str, message: &str, url: &str, display_host: &str) -> UrlPrompt {
    UrlPrompt {
        elicitation_request_id: request_id.to_string(),
        elicitation_id: format!("elicit-{request_id}"),
        tool_call_id: None,
        message: message.to_string(),
        url: url.to_string(),
        display_host: display_host.to_string(),
        subagent_id: None,
        subagent_label: None,
    }
}
