use std::mem;

use nmd_agent_backends::session_logs::{
    LogChannel, LogRecord, LogRecordEventOptions, log_record_to_transcript_events,
};
use nmd_agent_core::agent_client::{InlineImageSource, TranscriptEvent};
use nmd_agent_core::transcript_reducer::TranscriptReducer;
use nmd_agent_core::view_publisher::ViewPublisherConfig;
use nmd_base::id::{ChatId, TranscriptItemId};
use nmd_protocol::chat::{
    AssistantMessageItem, BlobRef, NoticeType, ToolCallStatus, TranscriptItem, ViewSlots,
};

use super::images::ExternalImageImporter;

const MAX_TOOL_OUTPUT_CHARS: usize = 8_000;

const REPLAY_EVENT_OPTIONS: LogRecordEventOptions = LogRecordEventOptions {
    initial_tool_status: ToolCallStatus::Completed,
    max_tool_output_chars: Some(MAX_TOOL_OUTPUT_CHARS),
    include_notices: true,
};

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
            reducer: TranscriptReducer::new_for_chat(
                ChatId::from(format!("external-replay-{source_prefix}")),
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
        mut record: LogRecord,
        image_importer: &mut ExternalImageImporter<'_>,
    ) {
        let mut pending_async_questions = None;
        let mut pending_notice_type = None;
        let mut record_ts = 0_u64;

        match &mut record {
            LogRecord::AssistantMessage {
                async_questions,
                timestamp_ms,
                ..
            } => {
                pending_async_questions = async_questions.take();
                record_ts = timestamp_ms.unwrap_or(0);
            }
            LogRecord::ToolCall { call_id, .. } if call_id.is_empty() => {
                *call_id = self.next_id("tool").as_str().to_string();
            }
            LogRecord::Notice { notice_type, .. } if *notice_type != NoticeType::General => {
                pending_notice_type = Some(*notice_type);
            }
            _ => {}
        }

        let items_before = self.reducer.items().len();
        let mut events = Vec::new();
        log_record_to_transcript_events(record, REPLAY_EVENT_OPTIONS, &mut events);

        for (event, timestamp_ms) in events {
            let ts = timestamp_ms.unwrap_or(0);

            match event {
                TranscriptEvent::UserMessage {
                    text,
                    images,
                    async_question_replies,
                    created_at_ms,
                } => {
                    let stored = import_images(&images, image_importer);

                    if text.is_empty() && stored.is_empty() {
                        continue;
                    }

                    self.reducer.apply_event(
                        TranscriptEvent::UserMessage {
                            text,
                            images: Vec::new(),
                            async_question_replies,
                            created_at_ms,
                        },
                        stored,
                        ts,
                    );
                }
                TranscriptEvent::AssistantImage(source) => {
                    if let Some(blob) = image_importer.import_source(&source) {
                        self.reducer.apply_event(
                            TranscriptEvent::AssistantImage(source),
                            vec![blob],
                            ts,
                        );
                    }
                }
                TranscriptEvent::ToolCallUpdated(mut update) => {
                    if update.tool_call_id.as_str().is_empty()
                        || !self.reducer.has_tool_call(&update.tool_call_id)
                    {
                        continue;
                    }

                    let images = mem::take(&mut update.images);
                    let stored = import_images(&images, image_importer);
                    self.reducer
                        .apply_event(TranscriptEvent::ToolCallUpdated(update), stored, ts);
                }
                other => {
                    self.reducer.apply_event(other, Vec::new(), ts);
                }
            }
        }

        if let Some(mut aq) = pending_async_questions {
            if self.reducer.items().len() > items_before
                && let Some(last_seq) = self.reducer.items().len().checked_sub(1)
                && let Some(TranscriptItem::AssistantMessage(existing)) =
                    self.reducer.items().get(last_seq).cloned()
            {
                let mut updated = existing;

                if aq.message_id.is_empty() {
                    aq.message_id = updated.id.as_str().to_string();
                }

                updated.async_questions = Some(aq);
                self.reducer
                    .publisher_mut()
                    .replace_item(last_seq, TranscriptItem::AssistantMessage(updated));
            } else {
                let turn = self.reducer.turn_counter().max(1);
                let id = self.next_id("asst");

                if aq.message_id.is_empty() {
                    aq.message_id = id.as_str().to_string();
                }

                self.reducer
                    .push_item(TranscriptItem::AssistantMessage(Box::new(
                        AssistantMessageItem {
                            id,
                            turn,
                            text: String::new(),
                            images: None,
                            async_questions: Some(aq),
                            streaming: false,
                            created_at_ms: record_ts,
                        },
                    )));
            }
        }

        if let Some(notice_type) = pending_notice_type
            && self.reducer.items().len() > items_before
            && let Some(last_seq) = self.reducer.items().len().checked_sub(1)
            && let Some(TranscriptItem::Notice(existing)) =
                self.reducer.items().get(last_seq).cloned()
        {
            let mut updated = existing;
            updated.notice_type = notice_type;
            self.reducer
                .publisher_mut()
                .replace_item(last_seq, TranscriptItem::Notice(updated));
        }

        self.reducer.finish_streaming_blocks();
    }

    pub(crate) fn into_items(self) -> Vec<TranscriptItem> {
        self.reducer.into_items()
    }
}

/// Routes decoded `LogRecord`s into primary and legacy hydrator tracks, selecting primary when
/// non-empty (needed for Codex rollout logs that include legacy `event_msg` mirrors).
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
                LogChannel::Primary => self.primary.apply_record(record, image_importer),
                LogChannel::Legacy => self.legacy.apply_record(record, image_importer),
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
    use std::slice;

    use nmd_agent_backends::session_logs::{ExternalPreviewCollector, LogToolResult};
    use nmd_agent_core::agent_client::ToolCallNormalizedMeta;
    use nmd_base::id::ExternalChatId;
    use nmd_protocol::chat::{NoticeLevel, ToolCallType, ToolDiff};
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

        let diff = ToolDiff {
            path: "src/lib.rs".to_string(),
            old_text: Some("let x = 1;".to_string()),
            new_text: "let x = 2;".to_string(),
            change_type: None,
            truncated: None,
            precomputed: None,
        };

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
                    normalized: ToolCallNormalizedMeta::default(),
                    timestamp_ms: Some(102),
                },
                LogRecord::ToolResult(Box::new(LogToolResult {
                    call_id: "call-1".to_string(),
                    name: Some("Edit".to_string()),
                    status: Some(ToolCallStatus::Failed),
                    output_text: Some("permission denied".to_string()),
                    diffs: vec![diff.clone()],
                    exit_code: Some(13),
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
                LogRecord::Notice {
                    level: NoticeLevel::Info,
                    notice_type: NoticeType::ContextCompacted,
                    message: "Compacted".to_string(),
                    timestamp_ms: Some(104),
                },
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
        assert_eq!(items.len(), 5);

        match &items[2] {
            TranscriptItem::ToolCall(tool) => {
                assert_eq!(tool.turn, 1);
                assert_eq!(tool.name, "Edit");
                assert_eq!(tool.status, ToolCallStatus::Failed);
                assert_eq!(tool.output_text.as_deref(), Some("permission denied"));
                assert_eq!(tool.diffs.as_deref(), Some(slice::from_ref(&diff)));
                assert_eq!(tool.exit_code, Some(13));
            }
            other => panic!("expected tool call, got {other:?}"),
        }

        match &items[3] {
            TranscriptItem::Notice(notice) => {
                assert_eq!(notice.notice_type, NoticeType::ContextCompacted);
                assert_eq!(notice.message, "Compacted");
            }
            other => panic!("expected notice, got {other:?}"),
        }

        match &items[4] {
            TranscriptItem::AssistantMessage(msg) => {
                assert!(!msg.streaming);
                assert_eq!(msg.text, "Done");
            }
            other => panic!("expected assistant message, got {other:?}"),
        }
    }
}
