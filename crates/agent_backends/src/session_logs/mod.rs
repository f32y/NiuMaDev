//! Unified single-pass JSONL session log decoders and reusable sinks shared across live
//! subagent history loaders (`claude`, `acp`) and external session scanning/hydration (`chat`).

pub mod antigravity;
pub mod claude;
pub mod codex;

use nmd_agent_core::agent_client::{
    InlineImageSource, LoadedSubagentHistory, SubagentDelta, ToolCallNormalizedMeta,
    ToolCallUpdateData, TranscriptEvent,
};
use nmd_agent_core::json_serde as js;
use nmd_agent_core::mcp_approvals::extract_mcp_target_from_tool_and_input;
use nmd_agent_core::normalize_common::{
    extract_tool_input_text, extract_tool_locations, infer_tool_kind_and_title,
};
use nmd_base::format::{
    collapse_whitespace_truncated, truncate_chars_ascii_ellipsis, truncate_chars_plain,
};
use nmd_base::id::{ExternalChatId, SubagentId, ToolCallId};
use nmd_chat_core::{
    extract_focus_label_from_value, extract_tool_input_summary, normalize_focus_label_text,
    summarize_tool_input_text,
};
use nmd_protocol::chat::{
    AsyncQuestionAttachment, NoticeLevel, NoticeType, ToolCallStatus, ToolCallType, ToolDiff,
    ToolLocation,
};
use nmd_protocol::workspace::{
    ExternalChatPreview, ExternalChatPreviewMessage, ExternalChatPreviewRole, ExternalChatSource,
};
use serde::Deserialize;
use serde_json::Value;

use crate::shared::acp_transport::extract_previewable_image_locations;

const MAX_PREVIEW_MESSAGE_CHARS: usize = 4_000;

/// Distinguishes a provider's primary transcript stream from its legacy fallback stream (Codex).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogChannel {
    Primary,
    Legacy,
}

/// Controls how deeply a codec parses each JSONL record.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeDetail {
    /// Extracts only metadata and user/assistant display text for summary & preview scans.
    SummaryOnly,
    /// Extracts full transcript records including thoughts, tools, diffs, images, and notices.
    Full,
}

/// Tail status observation emitted by Antigravity subagent logs for descriptor enrichment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlannerTailState {
    Running,
    DoneWithoutTools,
    Reset,
}

/// Metadata updates extracted from a single session log line.
#[derive(Clone, Debug, Default)]
pub struct LogMetaPatch {
    pub external_id: Option<String>,
    pub cwd: Option<String>,
    pub git_branch: Option<String>,
    pub model: Option<String>,
    pub tokens: Option<u64>,
    pub custom_title: Option<String>,
    pub ai_title: Option<String>,
    pub meta_title: Option<String>,
    pub excluded: bool,
    pub last_send_message: Option<String>,
    pub planner_tail: Option<PlannerTailState>,
}

/// Tool result payload emitted by session log decoders.
#[derive(Clone, Debug, Default)]
pub struct LogToolResult {
    pub call_id: String,
    pub name: Option<String>,
    pub status: Option<ToolCallStatus>,
    pub output_text: Option<String>,
    pub diffs: Vec<ToolDiff>,
    pub images: Vec<InlineImageSource>,
    pub exit_code: Option<i32>,
    pub timestamp_ms: Option<u64>,
}

/// Normalized event emitted by provider session log decoders.
#[derive(Clone, Debug)]
pub enum LogRecord {
    Timestamp(u64),
    Meta(Box<LogMetaPatch>),
    UserMessage {
        channel: LogChannel,
        text: String,
        images: Vec<InlineImageSource>,
        timestamp_ms: Option<u64>,
    },
    AssistantMessage {
        channel: LogChannel,
        text: String,
        images: Vec<InlineImageSource>,
        async_questions: Option<AsyncQuestionAttachment>,
        timestamp_ms: Option<u64>,
    },
    Thought {
        channel: LogChannel,
        text: String,
        timestamp_ms: Option<u64>,
    },
    ToolCall {
        channel: LogChannel,
        call_id: String,
        name: String,
        title: String,
        tool_type: ToolCallType,
        locations: Vec<ToolLocation>,
        input_text: Option<String>,
        normalized: ToolCallNormalizedMeta,
        timestamp_ms: Option<u64>,
    },
    ToolResult(Box<LogToolResult>),
    Notice {
        level: NoticeLevel,
        notice_type: NoticeType,
        message: String,
        timestamp_ms: Option<u64>,
    },
}

impl LogRecord {
    pub(crate) fn user_text(text: String, timestamp_ms: Option<u64>) -> Self {
        Self::UserMessage {
            channel: LogChannel::Primary,
            text,
            images: Vec::new(),
            timestamp_ms,
        }
    }

    pub(crate) fn assistant_text(text: String, timestamp_ms: Option<u64>) -> Self {
        Self::AssistantMessage {
            channel: LogChannel::Primary,
            text,
            images: Vec::new(),
            async_questions: None,
            timestamp_ms,
        }
    }

    pub(crate) fn thought(text: String, timestamp_ms: Option<u64>) -> Self {
        Self::Thought {
            channel: LogChannel::Primary,
            text,
            timestamp_ms,
        }
    }

    pub(crate) fn inferred_tool_call(
        call_id: String,
        name: String,
        args: Option<&Value>,
        timestamp_ms: Option<u64>,
    ) -> Self {
        let (tool_type, mut title) = infer_tool_kind_and_title(&name, args);
        let locations = extract_tool_locations(args);
        let input_text = extract_tool_input_text(&name, args);

        if name.eq_ignore_ascii_case("update_focus")
            && let Some(label) = extract_focus_label_from_value(args)
        {
            title = label;
        }

        let normalized = build_session_log_tool_meta(
            &name,
            &title,
            tool_type,
            &locations,
            args,
            input_text.as_deref(),
        );

        Self::ToolCall {
            channel: LogChannel::Primary,
            call_id,
            title,
            tool_type,
            locations,
            input_text,
            normalized,
            name,
            timestamp_ms,
        }
    }
}

/// Shared declarative token usage DTO used by Claude and Antigravity session log decoders.
#[derive(Default, Deserialize)]
#[serde(default)]
pub(crate) struct TokenUsageDto {
    #[serde(
        alias = "totalTokens",
        alias = "token_count",
        alias = "tokenCount",
        deserialize_with = "js::lenient_opt_u64"
    )]
    total_tokens: Option<u64>,
    #[serde(
        alias = "inputTokens",
        alias = "prompt_tokens",
        deserialize_with = "js::lenient_u64"
    )]
    input_tokens: u64,
    #[serde(deserialize_with = "js::lenient_u64")]
    cache_creation_input_tokens: u64,
    #[serde(
        alias = "cache_read_tokens",
        alias = "cacheReadTokens",
        deserialize_with = "js::lenient_u64"
    )]
    cache_read_input_tokens: u64,
    #[serde(
        alias = "outputTokens",
        alias = "completion_tokens",
        deserialize_with = "js::lenient_u64"
    )]
    output_tokens: u64,
}

impl TokenUsageDto {
    pub(crate) fn resolve(&self, prefer_total: bool) -> Option<u64> {
        let total = self.total_tokens.filter(|&val| val > 0);

        let sum = self
            .input_tokens
            .saturating_add(self.cache_creation_input_tokens)
            .saturating_add(self.cache_read_input_tokens)
            .saturating_add(self.output_tokens);
        let summed = (sum > 0).then_some(sum);

        if prefer_total {
            total.or(summed)
        } else {
            summed.or(total)
        }
    }
}

/// Shared session metadata accumulator used by both [`SummarySink`] and [`PreviewSink`].
#[derive(Default)]
pub struct SessionMetaAcc {
    pub external_id: Option<String>,
    pub cwd: Option<String>,
    pub git_branch: Option<String>,
    pub model: Option<String>,
    pub custom_title: Option<String>,
    pub ai_title: Option<String>,
    pub meta_title: Option<String>,
    pub first_user_text: Option<String>,
    pub created_at_ms: Option<u64>,
    pub updated_at_ms: Option<u64>,
    pub excluded: bool,
}

impl SessionMetaAcc {
    pub fn observe_timestamp(&mut self, ts: u64) {
        self.created_at_ms = Some(self.created_at_ms.map_or(ts, |prev| prev.min(ts)));
        self.updated_at_ms = Some(self.updated_at_ms.map_or(ts, |prev| prev.max(ts)));
    }

    pub fn observe_meta(&mut self, meta: &LogMetaPatch) -> bool {
        if meta.excluded {
            self.excluded = true;
            return false;
        }

        for (slot, src) in [
            (&mut self.external_id, &meta.external_id),
            (&mut self.cwd, &meta.cwd),
            (&mut self.git_branch, &meta.git_branch),
            (&mut self.meta_title, &meta.meta_title),
        ] {
            if slot.is_none() && src.is_some() {
                slot.clone_from(src);
            }
        }

        for (slot, src) in [
            (&mut self.model, &meta.model),
            (&mut self.custom_title, &meta.custom_title),
            (&mut self.ai_title, &meta.ai_title),
        ] {
            if src.is_some() {
                slot.clone_from(src);
            }
        }

        true
    }

    pub fn observe_user_text(&mut self, text: &str) {
        if self.first_user_text.is_none() && !text.is_empty() {
            self.first_user_text = Some(text.to_string());
        }
    }

    pub fn first_user_title(&self) -> Option<String> {
        self.first_user_truncated(120)
    }

    pub fn preview_snippet(&self) -> Option<String> {
        self.first_user_truncated(180)
    }

    fn first_user_truncated(&self, max_chars: usize) -> Option<String> {
        self.first_user_text
            .as_deref()
            .map(|text| collapse_whitespace_truncated(text, max_chars))
            .filter(|text| !text.is_empty())
    }
}

/// Shared summary sink across Claude, Codex, and Antigravity external session scans.
#[derive(Default)]
pub struct SummarySink {
    pub meta: SessionMetaAcc,
    pub primary_messages: u64,
    pub legacy_messages: u64,
    pub saw_any_message: bool,
}

impl SummarySink {
    /// Applies decoded records, returning `false` if the session was marked excluded (e.g. subagent).
    pub fn apply(&mut self, records: &[LogRecord], count_messages: bool) -> bool {
        for rec in records {
            match rec {
                LogRecord::Timestamp(ts) => self.meta.observe_timestamp(*ts),
                LogRecord::Meta(meta) => {
                    if !self.meta.observe_meta(meta) {
                        return false;
                    }
                }
                LogRecord::UserMessage { channel, text, .. } if !text.is_empty() => {
                    self.meta.observe_user_text(text);
                    self.record_message(*channel, count_messages);
                }
                LogRecord::AssistantMessage { channel, text, .. } if !text.is_empty() => {
                    self.record_message(*channel, count_messages);
                }
                _ => {}
            }
        }

        true
    }

    pub fn message_count(&self) -> u64 {
        if self.primary_messages > 0 {
            self.primary_messages
        } else {
            self.legacy_messages
        }
    }

    fn record_message(&mut self, channel: LogChannel, count_messages: bool) {
        self.saw_any_message = true;

        if count_messages {
            match channel {
                LogChannel::Primary => self.primary_messages += 1,
                LogChannel::Legacy => self.legacy_messages += 1,
            }
        }
    }
}

/// Bounded preview message accumulator for a single log channel.
pub struct ExternalPreviewCollector {
    max_messages: usize,
    messages: Vec<ExternalChatPreviewMessage>,
    total_messages: u64,
    stopped_early: bool,
}

impl ExternalPreviewCollector {
    pub fn new(max_messages: usize) -> Self {
        Self {
            max_messages,
            messages: Vec::new(),
            total_messages: 0,
            stopped_early: false,
        }
    }

    /// Records a preview message, returning `false` once `max_messages` is exceeded.
    pub fn push(
        &mut self,
        role: ExternalChatPreviewRole,
        text: &str,
        timestamp_ms: Option<u64>,
    ) -> bool {
        self.total_messages += 1;

        if self.messages.len() < self.max_messages {
            self.messages.push(ExternalChatPreviewMessage {
                role,
                text: truncate_chars_ascii_ellipsis(text, MAX_PREVIEW_MESSAGE_CHARS),
                timestamp_ms,
            });
            true
        } else {
            self.stopped_early = true;
            false
        }
    }

    pub fn total_messages(&self) -> u64 {
        self.total_messages
    }

    pub fn stopped_early(&self) -> bool {
        self.stopped_early
    }

    pub fn first_user_message(&self) -> Option<&str> {
        self.messages
            .iter()
            .find(|msg| msg.role == ExternalChatPreviewRole::User)
            .map(|msg| msg.text.as_str())
    }

    pub fn into_preview(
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

/// Dual-channel preview sink shared across Claude, Codex, and Antigravity preview scans.
pub struct PreviewSink {
    pub meta: SessionMetaAcc,
    pub primary: ExternalPreviewCollector,
    pub legacy: ExternalPreviewCollector,
}

impl PreviewSink {
    pub fn new(max_messages: usize) -> Self {
        Self {
            meta: SessionMetaAcc::default(),
            primary: ExternalPreviewCollector::new(max_messages),
            legacy: ExternalPreviewCollector::new(max_messages),
        }
    }

    /// Applies decoded records, returning `false` when the preview cap has been reached.
    pub fn apply(&mut self, records: &[LogRecord]) -> bool {
        for rec in records {
            match rec {
                LogRecord::Timestamp(ts) => self.meta.observe_timestamp(*ts),
                LogRecord::Meta(meta) => {
                    let _ = self.meta.observe_meta(meta);
                }
                LogRecord::UserMessage {
                    channel,
                    text,
                    timestamp_ms,
                    ..
                } if !text.is_empty() => {
                    self.meta.observe_user_text(text);

                    if !self.push_channel(
                        *channel,
                        ExternalChatPreviewRole::User,
                        text,
                        *timestamp_ms,
                    ) {
                        return false;
                    }
                }
                LogRecord::AssistantMessage {
                    channel,
                    text,
                    timestamp_ms,
                    ..
                } if !text.is_empty()
                    && !self.push_channel(
                        *channel,
                        ExternalChatPreviewRole::Assistant,
                        text,
                        *timestamp_ms,
                    ) =>
                {
                    return false;
                }
                _ => {}
            }
        }

        true
    }

    pub fn into_collector(self) -> ExternalPreviewCollector {
        if self.primary.total_messages() > 0 {
            self.primary
        } else {
            self.legacy
        }
    }

    fn push_channel(
        &mut self,
        channel: LogChannel,
        role: ExternalChatPreviewRole,
        text: &str,
        timestamp_ms: Option<u64>,
    ) -> bool {
        match channel {
            LogChannel::Primary => self.primary.push(role, text, timestamp_ms),
            LogChannel::Legacy => {
                self.legacy.push(role, text, timestamp_ms) || self.primary.total_messages() > 0
            }
        }
    }
}

/// Configuration controlling how [`log_record_to_transcript_events`] converts decoded log records.
#[derive(Clone, Copy, Debug)]
pub struct LogRecordEventOptions {
    pub initial_tool_status: ToolCallStatus,
    pub max_tool_output_chars: Option<usize>,
    pub include_notices: bool,
}

/// Converts a single decoded [`LogRecord`] into zero or more [`TranscriptEvent`]s paired with
/// optional timestamps so both live subagent loaders and external session replay share one path.
pub fn log_record_to_transcript_events(
    record: LogRecord,
    options: LogRecordEventOptions,
    out: &mut Vec<(TranscriptEvent, Option<u64>)>,
) {
    match record {
        LogRecord::UserMessage {
            text,
            images,
            timestamp_ms,
            ..
        } if !text.is_empty() || !images.is_empty() => {
            out.push((
                TranscriptEvent::UserMessage {
                    text,
                    images,
                    async_question_replies: None,
                    created_at_ms: timestamp_ms,
                },
                timestamp_ms,
            ));
        }
        LogRecord::Thought {
            text, timestamp_ms, ..
        } if !text.is_empty() => {
            out.push((TranscriptEvent::ThoughtTextDelta(text), timestamp_ms));
        }
        LogRecord::AssistantMessage {
            text,
            images,
            timestamp_ms,
            ..
        } => {
            if !text.is_empty() {
                out.push((TranscriptEvent::AssistantTextDelta(text), timestamp_ms));
            }

            for img in images {
                out.push((TranscriptEvent::AssistantImage(img), timestamp_ms));
            }
        }
        LogRecord::ToolCall {
            call_id,
            name,
            title,
            tool_type,
            locations,
            input_text,
            normalized,
            timestamp_ms,
            ..
        } => {
            out.push((
                TranscriptEvent::ToolCallStarted {
                    tool_call_id: ToolCallId::from(call_id),
                    name,
                    title,
                    tool_kind: tool_type,
                    status: options.initial_tool_status,
                    locations,
                    input_text,
                    normalized,
                },
                timestamp_ms,
            ));
        }
        LogRecord::ToolResult(result) => {
            let output_text = match options.max_tool_output_chars {
                Some(limit) => result
                    .output_text
                    .filter(|text| !text.trim().is_empty())
                    .map(|text| truncate_chars_ascii_ellipsis(&text, limit)),
                None => result.output_text,
            };

            out.push((
                TranscriptEvent::ToolCallUpdated(ToolCallUpdateData {
                    tool_call_id: ToolCallId::from(result.call_id),
                    name: result.name,
                    status: result.status,
                    diffs: result.diffs,
                    images: result.images,
                    output_text,
                    exit_code: result.exit_code,
                    ..ToolCallUpdateData::default()
                }),
                result.timestamp_ms,
            ));
        }
        LogRecord::Notice {
            level,
            message,
            timestamp_ms,
            ..
        } if options.include_notices => {
            out.push((TranscriptEvent::Notice { level, message }, timestamp_ms));
        }
        _ => {}
    }
}

pub(crate) fn build_session_log_tool_meta(
    name: &str,
    title: &str,
    tool_type: ToolCallType,
    locations: &[ToolLocation],
    raw_input: Option<&Value>,
    input_text: Option<&str>,
) -> ToolCallNormalizedMeta {
    let is_update_focus = name.eq_ignore_ascii_case("update_focus");
    let is_internal_progress = is_update_focus || name.eq_ignore_ascii_case("update_steps");

    let focus_label = if is_update_focus {
        extract_focus_label_from_value(raw_input)
            .or_else(|| normalize_focus_label_text(title))
            .or_else(|| {
                input_text.and_then(|raw| {
                    serde_json::from_str::<Value>(raw)
                        .ok()
                        .and_then(|val| extract_focus_label_from_value(Some(&val)))
                        .or_else(|| normalize_focus_label_text(raw))
                })
            })
    } else {
        None
    };

    let parsed_input = if raw_input.is_some() {
        None
    } else {
        input_text.and_then(|raw| serde_json::from_str::<Value>(raw).ok())
    };

    let effective_input = raw_input.or(parsed_input.as_ref());
    let mcp_target = extract_mcp_target_from_tool_and_input(name, effective_input);

    let is_image_reader = tool_type == ToolCallType::Read
        || matches!(
            name.to_ascii_lowercase().as_str(),
            "view_image"
                | "read_image"
                | "read_file"
                | "read"
                | "view_file"
                | "read_media"
                | "imageview"
        );

    let local_image_paths = if is_image_reader {
        extract_previewable_image_locations(locations).unwrap_or_default()
    } else {
        Vec::new()
    };

    let input_summary = extract_tool_input_summary(effective_input, tool_type)
        .or_else(|| input_text.and_then(|raw| summarize_tool_input_text(raw, tool_type)));

    ToolCallNormalizedMeta {
        input_summary,
        local_image_paths,
        mcp_target,
        is_internal_progress: is_internal_progress.then_some(true),
        focus_label,
    }
}

/// Sink turning decoded `LogRecord`s into a live `LoadedSubagentHistory` (`TranscriptEvent`s +
/// summary metadata patch) for Claude and Antigravity subagents.
#[derive(Default)]
pub struct SubagentHistorySink {
    pub events: Vec<TranscriptEvent>,
    pub observed_model: Option<String>,
    pub latest_tokens: Option<u64>,
    pub last_assistant_text: Option<String>,
    pub last_send_message: Option<String>,
}

const SUBAGENT_EVENT_OPTIONS: LogRecordEventOptions = LogRecordEventOptions {
    initial_tool_status: ToolCallStatus::InProgress,
    max_tool_output_chars: None,
    include_notices: false,
};

impl SubagentHistorySink {
    pub fn apply(&mut self, records: impl IntoIterator<Item = LogRecord>) {
        let mut converted = Vec::new();

        for rec in records {
            match &rec {
                LogRecord::Meta(meta) => {
                    if let Some(model) = &meta.model {
                        self.observed_model = Some(model.clone());
                    }

                    self.latest_tokens = self.latest_tokens.max(meta.tokens);

                    if let Some(msg) = &meta.last_send_message {
                        self.last_send_message = Some(msg.clone());
                    }

                    continue;
                }
                LogRecord::AssistantMessage { text, .. } if !text.is_empty() => {
                    self.last_assistant_text = Some(text.clone());
                }
                _ => {}
            }

            converted.clear();
            log_record_to_transcript_events(rec, SUBAGENT_EVENT_OPTIONS, &mut converted);
            self.events
                .extend(converted.drain(..).map(|(event, _)| event));
        }
    }

    pub fn into_loaded_history(
        self,
        subagent_id: &SubagentId,
        base_descriptor: Option<SubagentDelta>,
        max_preview_chars: usize,
        refresh_if_non_terminal: bool,
    ) -> Option<LoadedSubagentHistory> {
        if self.events.is_empty()
            && base_descriptor.is_none()
            && self.observed_model.is_none()
            && self.latest_tokens.is_none()
        {
            return None;
        }

        let last_msg = self
            .last_assistant_text
            .or(self.last_send_message)
            .map(|text| truncate_chars_plain(text.trim(), max_preview_chars));

        let summary_patch = base_descriptor
            .or_else(|| {
                (self.observed_model.is_some()
                    || self.latest_tokens.is_some()
                    || last_msg.is_some())
                .then(|| SubagentDelta::new(subagent_id.clone()))
            })
            .map(|mut delta| {
                delta.subagent_id = subagent_id.clone();
                delta.model = delta.model.or(self.observed_model);
                delta.tokens = delta.tokens.max(self.latest_tokens);
                delta.last_message = delta.last_message.or(last_msg);
                delta.with_has_transcript(true)
            });

        let is_terminal = summary_patch
            .as_ref()
            .and_then(|d| d.status)
            .is_some_and(|status| status.is_terminal());

        Some(LoadedSubagentHistory {
            events: self.events,
            summary_patch,
            refresh_on_reopen: refresh_if_non_terminal && !is_terminal,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_record_to_transcript_events_preserves_tool_result_fields_and_truncates() {
        let mut out = Vec::new();

        let diff = ToolDiff {
            path: "src/lib.rs".to_string(),
            old_text: Some("old".to_string()),
            new_text: "new".to_string(),
            change_type: None,
            truncated: None,
            precomputed: None,
        };

        log_record_to_transcript_events(
            LogRecord::ToolResult(Box::new(LogToolResult {
                call_id: "c-1".to_string(),
                name: Some("Edit".to_string()),
                status: Some(ToolCallStatus::Completed),
                output_text: Some("abcdefghij".to_string()),
                diffs: vec![diff.clone()],
                images: Vec::new(),
                exit_code: Some(0),
                timestamp_ms: Some(42),
            })),
            LogRecordEventOptions {
                initial_tool_status: ToolCallStatus::Completed,
                max_tool_output_chars: Some(6),
                include_notices: true,
            },
            &mut out,
        );

        assert_eq!(out.len(), 1);
        assert_eq!(out[0].1, Some(42));

        match &out[0].0 {
            TranscriptEvent::ToolCallUpdated(update) => {
                assert_eq!(update.tool_call_id, ToolCallId::from("c-1"));
                assert_eq!(update.name.as_deref(), Some("Edit"));
                assert_eq!(update.status, Some(ToolCallStatus::Completed));
                assert_eq!(update.diffs, vec![diff]);
                assert_eq!(update.exit_code, Some(0));
                assert_eq!(update.output_text.as_deref(), Some("abcdef..."));
            }
            other => panic!("expected ToolCallUpdated, got {other:?}"),
        }
    }
}
