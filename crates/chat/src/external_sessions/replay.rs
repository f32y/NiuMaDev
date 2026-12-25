use nmd_agent_core::agent_client::{ToolCallUpdateData, TranscriptEvent};
use nmd_agent_core::transcript_reducer::TranscriptReducer;
use nmd_agent_core::view_publisher::ViewPublisherConfig;
use nmd_base::id::{ChatId, ExternalChatId, ToolCallId, TranscriptItemId};
use nmd_chat_core::normalize_update_focus_tool;
use nmd_protocol::chat::{
    AssistantMessageItem, AsyncQuestionAttachment, BlobRef, NoticeItem, NoticeLevel, NoticeType,
    ThoughtItem, ToolCallItem, ToolCallStatus, ToolCallType, ToolLocation, TranscriptItem,
    UserMessageItem, ViewSlots,
};
use nmd_protocol::workspace::{
    ExternalChatPreview, ExternalChatPreviewMessage, ExternalChatPreviewRole, ExternalChatSource,
};

use super::paths::truncate_chars;

const MAX_TOOL_OUTPUT_CHARS: usize = 8_000;
const MAX_PREVIEW_MESSAGE_CHARS: usize = 4_000;

/// Shared bounded preview accumulator used across Claude, Codex, and Antigravity JSONL previews.
pub(crate) struct ExternalPreviewCollector {
    max_messages: usize,
    messages: Vec<ExternalChatPreviewMessage>,
    total_messages: u64,
    stopped_early: bool,
}

impl ExternalPreviewCollector {
    pub(crate) fn new(max_messages: usize) -> Self {
        Self {
            max_messages,
            messages: Vec::new(),
            total_messages: 0,
            stopped_early: false,
        }
    }

    /// Records a preview message, returning `false` once `max_messages` is exceeded.
    pub(crate) fn push(
        &mut self,
        role: ExternalChatPreviewRole,
        text: &str,
        timestamp_ms: Option<u64>,
    ) -> bool {
        self.total_messages += 1;

        if self.messages.len() < self.max_messages {
            self.messages.push(ExternalChatPreviewMessage {
                role,
                text: truncate_chars(text, MAX_PREVIEW_MESSAGE_CHARS),
                timestamp_ms,
            });
            true
        } else {
            self.stopped_early = true;
            false
        }
    }

    pub(crate) fn total_messages(&self) -> u64 {
        self.total_messages
    }

    pub(crate) fn stopped_early(&self) -> bool {
        self.stopped_early
    }

    pub(crate) fn first_user_message(&self) -> Option<&str> {
        self.messages
            .iter()
            .find(|msg| msg.role == ExternalChatPreviewRole::User)
            .map(|msg| msg.text.as_str())
    }

    pub(crate) fn into_preview(
        self,
        source: ExternalChatSource,
        external_chat_id: &ExternalChatId,
        title: String,
        cwd: Option<String>,
    ) -> ExternalChatPreview {
        ExternalChatPreview {
            source,
            external_chat_id: external_chat_id.clone(),
            title,
            cwd,
            message_count: if self.stopped_early {
                0
            } else {
                self.total_messages
            },
            truncated: self.stopped_early || self.total_messages > self.messages.len() as u64,
            messages: self.messages,
        }
    }
}

/// Shared replay hydrator routing external JSONL sessions through [`TranscriptReducer`] so
/// turn numbering, tool call indexing, tool result patching, and focus/HTML normalization stay
/// consistent across all external session sources.
pub(crate) struct ExternalReplayHydrator {
    source_prefix: &'static str,
    seq: u64,
    reducer: TranscriptReducer,
}

impl ExternalReplayHydrator {
    pub(crate) fn new(source_prefix: &'static str) -> Self {
        Self {
            source_prefix,
            seq: 0,
            reducer: TranscriptReducer::new(
                ChatId::from(format!("external-replay-{source_prefix}")),
                Vec::new(),
                ViewSlots::default(),
                ViewPublisherConfig::default(),
            ),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.reducer.items().is_empty()
    }

    pub(crate) fn has_tool_call(&self, call_id: &str) -> bool {
        !call_id.is_empty()
            && self
                .reducer
                .has_tool_call(&ToolCallId::from(call_id.to_string()))
    }

    pub(crate) fn next_id(&mut self, kind: &str) -> TranscriptItemId {
        self.seq += 1;
        TranscriptItemId::from(format!("imp-{}-{kind}-{}", self.source_prefix, self.seq))
    }

    pub(crate) fn push_user(
        &mut self,
        id_kind: &str,
        text: String,
        attachments: Vec<BlobRef>,
        created_at_ms: u64,
    ) {
        let turn = self.reducer.next_turn();
        let id = self.next_id(id_kind);

        self.reducer
            .push_item(TranscriptItem::UserMessage(Box::new(UserMessageItem {
                id,
                turn,
                text,
                attachments,
                references: None,
                created_at_ms,
            })));
    }

    pub(crate) fn push_assistant(
        &mut self,
        id_kind: &str,
        text: String,
        images: Option<Vec<BlobRef>>,
        async_questions: Option<AsyncQuestionAttachment>,
        created_at_ms: u64,
    ) {
        let id = self.next_id(id_kind);
        self.push_assistant_with_id(id, text, images, async_questions, created_at_ms);
    }

    pub(crate) fn push_assistant_with_id(
        &mut self,
        id: TranscriptItemId,
        text: String,
        images: Option<Vec<BlobRef>>,
        async_questions: Option<AsyncQuestionAttachment>,
        created_at_ms: u64,
    ) {
        let turn = self.reducer.turn_counter().max(1);

        self.reducer
            .push_item(TranscriptItem::AssistantMessage(Box::new(
                AssistantMessageItem {
                    id,
                    turn,
                    text,
                    images,
                    async_questions,
                    streaming: false,
                    created_at_ms,
                },
            )));
    }

    pub(crate) fn push_thought(&mut self, text: String, created_at_ms: u64) {
        let turn = self.reducer.turn_counter().max(1);
        let id = self.next_id("thought");

        self.reducer
            .push_item(TranscriptItem::Thought(Box::new(ThoughtItem {
                id,
                turn,
                text,
                streaming: false,
                created_at_ms,
            })));
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn push_tool_call(
        &mut self,
        call_id: &str,
        name: String,
        title: String,
        tool_type: ToolCallType,
        locations: Vec<ToolLocation>,
        input_text: Option<String>,
        created_at_ms: u64,
    ) {
        let turn = self.reducer.turn_counter().max(1);
        let item_id = self.next_id("tool");

        let tool_call_id = if call_id.is_empty() {
            ToolCallId::from(item_id.as_str().to_string())
        } else {
            ToolCallId::from(call_id.to_string())
        };

        let mut item = ToolCallItem {
            id: item_id,
            turn,
            tool_call_id,
            name,
            title,
            tool_type,
            status: ToolCallStatus::Completed,
            locations,
            diffs: None,
            images: None,
            html_render: None,
            input_text,
            output_text: None,
            exit_code: None,
            created_at_ms,
        };
        normalize_update_focus_tool(&mut item);

        self.reducer
            .push_item(TranscriptItem::ToolCall(Box::new(item)));
    }

    pub(crate) fn apply_tool_result(
        &mut self,
        call_id: &str,
        status: Option<ToolCallStatus>,
        output_text: Option<String>,
        images: Vec<BlobRef>,
        created_at_ms: u64,
    ) {
        if call_id.is_empty() {
            return;
        }

        let tool_call_id = ToolCallId::from(call_id.to_string());

        if !self.reducer.has_tool_call(&tool_call_id) {
            return;
        }

        let output_text = output_text
            .filter(|text| !text.trim().is_empty())
            .map(|text| truncate_chars(&text, MAX_TOOL_OUTPUT_CHARS));

        self.reducer.apply_event(
            TranscriptEvent::ToolCallUpdated(ToolCallUpdateData {
                tool_call_id,
                name: None,
                title: None,
                tool_type: None,
                status,
                locations: Vec::new(),
                diffs: Vec::new(),
                images: Vec::new(),
                input_text: None,
                output_text,
                exit_code: None,
            }),
            images,
            created_at_ms,
        );
    }

    pub(crate) fn push_notice(
        &mut self,
        level: NoticeLevel,
        notice_type: NoticeType,
        message: String,
        created_at_ms: u64,
    ) {
        let turn = self.reducer.turn_counter().max(1);
        let id = self.next_id("notice");

        self.reducer
            .push_item(TranscriptItem::Notice(Box::new(NoticeItem {
                id,
                turn,
                level,
                notice_type,
                message,
                created_at_ms,
            })));
    }

    pub(crate) fn into_items(self) -> Vec<TranscriptItem> {
        self.reducer.into_items()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_collector_truncates_and_tracks_early_stop() {
        let mut collector = ExternalPreviewCollector::new(2);
        assert!(collector.push(ExternalChatPreviewRole::User, "first", Some(10)));
        assert!(collector.push(ExternalChatPreviewRole::Assistant, "second", Some(20)));
        assert!(!collector.push(ExternalChatPreviewRole::User, "third", Some(30)));
        assert!(collector.stopped_early());
        assert_eq!(collector.first_user_message(), Some("first"));

        let preview = collector.into_preview(
            ExternalChatSource::Claude,
            &ExternalChatId::from("ext-1"),
            "Title".to_string(),
            None,
        );
        assert!(preview.truncated);
        assert_eq!(preview.message_count, 0);
        assert_eq!(preview.messages.len(), 2);
    }

    #[test]
    fn replay_hydrator_routes_tool_results_and_ignores_orphans_via_transcript_reducer() {
        let mut hydrator = ExternalReplayHydrator::new("test");
        hydrator.push_user("user", "Inspect file".to_string(), Vec::new(), 100);
        hydrator.push_thought("Checking".to_string(), 101);

        hydrator.push_tool_call(
            "call-1",
            "Read".to_string(),
            "Read src/lib.rs".to_string(),
            ToolCallType::Read,
            Vec::new(),
            None,
            102,
        );

        hydrator.apply_tool_result(
            "call-1",
            Some(ToolCallStatus::Failed),
            Some("permission denied".to_string()),
            Vec::new(),
            103,
        );

        hydrator.apply_tool_result(
            "orphan-call",
            Some(ToolCallStatus::Failed),
            Some("should be ignored".to_string()),
            Vec::new(),
            104,
        );

        hydrator.push_assistant("asst", "Done".to_string(), None, None, 105);

        let items = hydrator.into_items();
        assert_eq!(items.len(), 4);

        match &items[2] {
            TranscriptItem::ToolCall(tool) => {
                assert_eq!(tool.turn, 1);
                assert_eq!(tool.status, ToolCallStatus::Failed);
                assert_eq!(tool.output_text.as_deref(), Some("permission denied"));
            }
            other => panic!("expected tool call, got {other:?}"),
        }
    }
}
