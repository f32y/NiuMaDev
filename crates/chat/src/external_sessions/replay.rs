use nmd_agent_backends::session_logs::{LogChannel, LogRecord};
use nmd_agent_core::agent_client::{InlineImageSource, ToolCallUpdateData, TranscriptEvent};
use nmd_agent_core::transcript_reducer::TranscriptReducer;
use nmd_agent_core::view_publisher::ViewPublisherConfig;
use nmd_base::id::{ChatId, ToolCallId, TranscriptItemId};
use nmd_chat_core::normalize_update_focus_tool;
use nmd_protocol::chat::{
    AssistantMessageItem, BlobRef, NoticeItem, NoticeLevel, NoticeType, ThoughtItem, ToolCallItem,
    ToolCallStatus, ToolCallType, ToolLocation, TranscriptItem, UserMessageItem, ViewSlots,
};

use super::images::ExternalImageImporter;
use super::paths::truncate_chars;

const MAX_TOOL_OUTPUT_CHARS: usize = 8_000;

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

    fn next_id(&mut self, kind: &str) -> TranscriptItemId {
        self.seq += 1;
        TranscriptItemId::from(format!("imp-{}-{kind}-{}", self.source_prefix, self.seq))
    }

    pub(crate) fn apply_record(
        &mut self,
        record: LogRecord,
        image_importer: &mut ExternalImageImporter<'_>,
        id_prefix: &str,
    ) {
        match record {
            LogRecord::UserMessage {
                text,
                images,
                timestamp_ms,
                ..
            } => {
                let attachments = import_images(&images, image_importer);

                if !text.is_empty() || !attachments.is_empty() {
                    let turn = self.reducer.next_turn();
                    let id = self.next_id(&format!("{id_prefix}user"));

                    self.reducer.push_item(TranscriptItem::UserMessage(Box::new(
                        UserMessageItem {
                            id,
                            turn,
                            text,
                            attachments,
                            references: None,
                            created_at_ms: timestamp_ms.unwrap_or(0),
                        },
                    )));
                }
            }
            LogRecord::AssistantMessage {
                text,
                images,
                mut async_questions,
                timestamp_ms,
                ..
            } => {
                let imported = import_images(&images, image_importer);
                let attached = (!imported.is_empty()).then_some(imported);

                if !text.is_empty() || attached.is_some() || async_questions.is_some() {
                    let turn = self.reducer.turn_counter().max(1);
                    let id = self.next_id(&format!("{id_prefix}asst"));

                    if let Some(ref mut aq) = async_questions
                        && aq.message_id.is_empty()
                    {
                        aq.message_id = id.as_str().to_string();
                    }

                    self.reducer
                        .push_item(TranscriptItem::AssistantMessage(Box::new(
                            AssistantMessageItem {
                                id,
                                turn,
                                text,
                                images: attached,
                                async_questions,
                                streaming: false,
                                created_at_ms: timestamp_ms.unwrap_or(0),
                            },
                        )));
                }
            }
            LogRecord::Thought {
                text, timestamp_ms, ..
            } => {
                let turn = self.reducer.turn_counter().max(1);
                let id = self.next_id("thought");

                self.reducer
                    .push_item(TranscriptItem::Thought(Box::new(ThoughtItem {
                        id,
                        turn,
                        text,
                        streaming: false,
                        created_at_ms: timestamp_ms.unwrap_or(0),
                    })));
            }
            LogRecord::ToolCall {
                call_id,
                name,
                title,
                tool_type,
                locations,
                input_text,
                timestamp_ms,
                ..
            } => {
                self.push_tool_call(
                    &call_id,
                    name,
                    title,
                    tool_type,
                    locations,
                    input_text,
                    timestamp_ms.unwrap_or(0),
                );
            }
            LogRecord::ToolResult(result) => {
                let imported = import_images(&result.images, image_importer);

                self.apply_tool_result(
                    &result.call_id,
                    result.status,
                    result.output_text,
                    imported,
                    result.timestamp_ms.unwrap_or(0),
                );
            }
            LogRecord::Notice {
                level,
                notice_type,
                message,
                timestamp_ms,
            } => {
                self.push_notice(level, notice_type, message, timestamp_ms.unwrap_or(0));
            }
            LogRecord::Timestamp(_) | LogRecord::Meta(_) => {}
        }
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

    fn push_notice(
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

/// Routes decoded `LogRecord`s into primary and legacy hydrator tracks, selecting primary when
/// non-empty (needed for Codex rollout logs that carry legacy `event_msg` mirrors).
pub(crate) struct DualChannelHydrator {
    primary: ExternalReplayHydrator,
    legacy: ExternalReplayHydrator,
}

impl DualChannelHydrator {
    pub(crate) fn new(source_prefix: &'static str) -> Self {
        Self {
            primary: ExternalReplayHydrator::new(source_prefix),
            legacy: ExternalReplayHydrator::new(source_prefix),
        }
    }

    pub(crate) fn apply_records(
        &mut self,
        records: impl IntoIterator<Item = LogRecord>,
        image_importer: &mut ExternalImageImporter<'_>,
    ) {
        for record in records {
            let channel = match &record {
                LogRecord::UserMessage { channel, .. }
                | LogRecord::AssistantMessage { channel, .. }
                | LogRecord::Thought { channel, .. }
                | LogRecord::ToolCall { channel, .. } => *channel,
                LogRecord::ToolResult(_) | LogRecord::Notice { .. } => LogChannel::Primary,
                LogRecord::Timestamp(_) | LogRecord::Meta(_) => continue,
            };

            match channel {
                LogChannel::Primary => self.primary.apply_record(record, image_importer, ""),
                LogChannel::Legacy => self.legacy.apply_record(record, image_importer, "legacy-"),
            }
        }
    }

    pub(crate) fn into_items(self) -> Vec<TranscriptItem> {
        if !self.primary.is_empty() {
            self.primary.into_items()
        } else {
            self.legacy.into_items()
        }
    }
}

fn import_images(
    sources: &[InlineImageSource],
    importer: &mut ExternalImageImporter<'_>,
) -> Vec<BlobRef> {
    sources
        .iter()
        .filter_map(|source| importer.import_source(source))
        .collect()
}

#[cfg(test)]
mod tests {
    use nmd_agent_backends::session_logs::{ExternalPreviewCollector, LogToolResult};
    use nmd_base::id::ExternalChatId;
    use nmd_protocol::workspace::{ExternalChatPreviewRole, ExternalChatSource};
    use nmd_storage::blob_store::BlobStore;
    use tempfile::tempdir;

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
        let tmp = tempdir().expect("tempdir");
        let blobs = BlobStore::open(tmp.path().join("blobs")).expect("blobs");
        let mut importer = ExternalImageImporter::new(&blobs);
        let mut hydrator = DualChannelHydrator::new("test");

        hydrator.apply_records(
            [
                LogRecord::UserMessage {
                    channel: LogChannel::Primary,
                    text: "Inspect file".to_string(),
                    images: Vec::new(),
                    timestamp_ms: Some(100),
                },
                LogRecord::Thought {
                    channel: LogChannel::Primary,
                    text: "Checking".to_string(),
                    timestamp_ms: Some(101),
                },
                LogRecord::ToolCall {
                    channel: LogChannel::Primary,
                    call_id: "call-1".to_string(),
                    name: "Read".to_string(),
                    title: "Read src/lib.rs".to_string(),
                    tool_type: ToolCallType::Read,
                    locations: Vec::new(),
                    input_text: None,
                    timestamp_ms: Some(102),
                },
                LogRecord::ToolResult(Box::new(LogToolResult {
                    call_id: "call-1".to_string(),
                    status: Some(ToolCallStatus::Failed),
                    output_text: Some("permission denied".to_string()),
                    timestamp_ms: Some(103),
                    ..LogToolResult::default()
                })),
                LogRecord::ToolResult(Box::new(LogToolResult {
                    call_id: "orphan-call".to_string(),
                    status: Some(ToolCallStatus::Failed),
                    output_text: Some("should be ignored".to_string()),
                    timestamp_ms: Some(104),
                    ..LogToolResult::default()
                })),
                LogRecord::AssistantMessage {
                    channel: LogChannel::Primary,
                    text: "Done".to_string(),
                    images: Vec::new(),
                    async_questions: None,
                    timestamp_ms: Some(105),
                },
            ],
            &mut importer,
        );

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
