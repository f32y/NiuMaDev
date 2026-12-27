pub use nmd_protocol::chat::{PermissionDecision, QuestionDecision, UrlDecision};

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::{fmt, iter};

use nmd_base::FieldPatch;
use nmd_base::id::{BackgroundTaskId, ExternalChatId, ProviderId, SubagentId, ToolCallId};
use nmd_platform::ProcessTracker;
use nmd_protocol::chat::{
    ArtifactStatus, ArtifactType, AsyncQuestionAnswer, BackgroundTask, ChatConfigOption,
    ChatSessionStats, ContextComposition, ContextUsage, FileReference, McpToolTarget, NoticeLevel,
    PermissionPrompt, PlanStep, QuestionPrompt, RewindCapabilities, RewindScope, SlashCommand,
    SteeringMode, SubagentOperation, SubagentStatus, SubagentStopOutcome, ToolCallStatus,
    ToolCallType, ToolDiff, ToolLocation, UrlPrompt,
};
use nmd_storage::mcp::McpServerConfig;
use serde_json::{Map, Value};
use tokio::sync::{mpsc, oneshot};

use crate::error::ChatError;
use crate::harness::{NormalizedQuotaUpdate, QuotaProbeOutcome};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Driver-declared behavioral policy governing background work, subagent refresh,
/// client-side full-access overlay, and auto-mode MCP permissions inside `ActiveChat`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ClientSessionPolicy {
    pub auto_allows_mcp_in_auto_mode: bool,
    pub supports_reactive_background_activity: bool,
    pub supports_client_side_full_access_overlay: bool,
    pub force_refresh_unsettled_subagents_on_open: bool,
    pub awaits_background_work_after_turn: bool,
    pub cancel_turn_stops_only_non_background_work: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClientCapabilities {
    pub supports_images: bool,
    pub supports_load: bool,
    pub supports_resume: bool,
    pub supports_fork: bool,
    pub supports_list: bool,
    pub supports_additional_dirs: bool,
    pub supports_rewind_conversation: bool,
    pub supports_rewind_files: bool,
    pub steering_mode: Option<SteeringMode>,
    pub session_policy: Option<ClientSessionPolicy>,
}

/// Normalizes and deduplicates additional workspace directories, omitting blanks and any
/// entry identical to `cwd`.
pub fn sanitize_additional_dirs(cwd: &str, additional_dirs: &[String]) -> Vec<String> {
    let trimmed_cwd = cwd.trim();
    let mut result = Vec::new();

    for raw in additional_dirs {
        let trimmed = raw.trim();

        if trimmed.is_empty() || trimmed == trimmed_cwd {
            continue;
        }
        if !result.iter().any(|existing| existing == trimmed) {
            result.push(trimmed.to_string());
        }
    }

    result
}

/// Builds the full ordered list of workspace roots `[cwd, ...additional_dirs]` with blanks
/// removed and duplicates eliminated while preserving order.
pub fn build_workspace_roots(cwd: &str, additional_dirs: &[String]) -> Vec<String> {
    let trimmed_cwd = cwd.trim();
    let mut roots = Vec::new();

    if !trimmed_cwd.is_empty() {
        roots.push(trimmed_cwd.to_string());
    }

    roots.extend(sanitize_additional_dirs(trimmed_cwd, additional_dirs));

    roots
}

impl ClientCapabilities {
    pub fn rewind_capabilities(&self) -> RewindCapabilities {
        RewindCapabilities {
            conversation: self.supports_rewind_conversation,
            files: self.supports_rewind_files,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurnCheckpointType {
    UserMessage,
    AssistantMessage,
    RemoteTurn,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RewindChatRequest {
    pub external_chat_id: ExternalChatId,
    pub cwd: String,
    pub additional_dirs: Vec<String>,
    pub mcp_servers: Vec<McpServerConfig>,
    pub scope: RewindScope,
    pub target_turn: u32,
    pub turns_to_rollback: usize,
    pub target_user_message_id: Option<String>,
    pub previous_assistant_message_id: Option<String>,
    pub target_remote_turn_id: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RewindChatOutcome {
    pub new_external_chat_id: Option<ExternalChatId>,
    pub config_options: Option<Vec<ChatConfigOption>>,
    pub commands: Option<Vec<SlashCommand>>,
    pub files_changed: Option<Vec<String>>,
    pub insertions: Option<u64>,
    pub deletions: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InitializeOutcome {
    pub agent_name: Option<String>,
    pub agent_version: Option<String>,
    pub capabilities: ClientCapabilities,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatSessionStart {
    pub external_chat_id: ExternalChatId,
    pub config_options: Vec<ChatConfigOption>,
    pub commands: Vec<SlashCommand>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListedExternalChat {
    pub external_chat_id: ExternalChatId,
    pub cwd: Option<String>,
    pub title: Option<String>,
    pub updated_at_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromptImagePayload {
    pub media_type: String,
    pub base64_data: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InlineImageSource {
    Base64 {
        media_type: Option<String>,
        base64_data: String,
    },
    LocalFile {
        path: String,
    },
}

/// Extracts an inline image payload from Anthropic, MCP/ACP, OpenAI/Codex, or DSH content blocks.
pub fn extract_inline_image_from_block(block: Option<&Value>) -> Option<InlineImageSource> {
    let obj = block?.as_object()?;
    let block_type = obj.get("type").and_then(Value::as_str);

    match block_type {
        Some("content") => extract_inline_image_from_block(obj.get("content")),
        Some("resource") => {
            let resource = obj.get("resource").and_then(Value::as_object)?;
            let mime = extract_media_type_field(resource)?;

            if !mime.to_ascii_lowercase().starts_with("image/") {
                return None;
            }

            let blob = resource
                .get("blob")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|val| !val.is_empty())?;

            Some(InlineImageSource::Base64 {
                media_type: Some(mime),
                base64_data: blob.to_string(),
            })
        }
        Some("image" | "input_image" | "output_image" | "image_url" | "file") => {
            let explicit_mime = extract_media_type_field(obj);

            if block_type == Some("file")
                && !explicit_mime
                    .as_deref()
                    .is_some_and(|mime| mime.to_ascii_lowercase().starts_with("image/"))
            {
                return None;
            }

            if let Some(source) = obj.get("source").and_then(Value::as_object) {
                let source_type = source.get("type").and_then(Value::as_str);

                if matches!(source_type, None | Some("base64"))
                    && let Some(raw_data) = source
                        .get("data")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|val| !val.is_empty())
                {
                    if let Some((mime, payload)) = parse_base64_data_image_url(raw_data) {
                        return Some(InlineImageSource::Base64 {
                            media_type: Some(mime),
                            base64_data: payload,
                        });
                    }

                    return Some(InlineImageSource::Base64 {
                        media_type: extract_media_type_field(source).or(explicit_mime),
                        base64_data: raw_data.to_string(),
                    });
                }
            }

            for key in ["data", "image"] {
                if let Some(raw) = obj
                    .get(key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|val| !val.is_empty())
                {
                    if let Some((mime, payload)) = parse_base64_data_image_url(raw) {
                        return Some(InlineImageSource::Base64 {
                            media_type: Some(mime),
                            base64_data: payload,
                        });
                    }
                    if !looks_like_non_data_uri(raw) {
                        return Some(InlineImageSource::Base64 {
                            media_type: explicit_mime,
                            base64_data: raw.to_string(),
                        });
                    }
                }
            }

            for key in ["image_url", "imageUrl", "url"] {
                let candidate = match obj.get(key) {
                    Some(Value::String(url)) => Some(url.as_str()),
                    Some(Value::Object(nested)) => nested.get("url").and_then(Value::as_str),
                    _ => None,
                };

                if let Some(url) = candidate
                    && let Some((mime, payload)) = parse_base64_data_image_url(url)
                {
                    return Some(InlineImageSource::Base64 {
                        media_type: Some(mime),
                        base64_data: payload,
                    });
                }
            }

            None
        }
        _ => None,
    }
}

/// Extracts all inline image payloads from either a JSON array of blocks or a single content block.
pub fn extract_inline_images_from_value(value: Option<&Value>) -> Vec<InlineImageSource> {
    match value {
        Some(Value::Array(entries)) => entries
            .iter()
            .filter_map(|entry| extract_inline_image_from_block(Some(entry)))
            .collect(),
        Some(Value::Object(_)) => extract_inline_image_from_block(value).into_iter().collect(),
        _ => Vec::new(),
    }
}

fn extract_media_type_field(obj: &Map<String, Value>) -> Option<String> {
    for key in ["media_type", "mediaType", "mimeType", "mime_type"] {
        if let Some(val) = obj
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|val| !val.is_empty())
        {
            return Some(val.to_string());
        }
    }

    None
}

fn looks_like_non_data_uri(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("file://")
}

fn parse_base64_data_image_url(raw: &str) -> Option<(String, String)> {
    let trimmed = raw.trim();
    let prefix_len = "data:".len();

    if trimmed.len() < prefix_len || !trimmed[..prefix_len].eq_ignore_ascii_case("data:") {
        return None;
    }

    let rest = &trimmed[prefix_len..];
    let (meta, payload) = rest.split_once(',')?;
    let mut parts = meta.split(';');
    let mime = parts.next()?.trim().to_ascii_lowercase();

    if !mime.starts_with("image/") {
        return None;
    }

    let is_base64 = parts.any(|part| part.trim().eq_ignore_ascii_case("base64"));

    if !is_base64 || payload.trim().is_empty() {
        return None;
    }

    Some((mime, payload.trim().to_string()))
}

pub const MAX_CHAT_TITLE_CHARS: usize = 200;
const PROVISIONAL_TITLE_MAX_CHARS: usize = 60;

/// Normalizes a raw conversation title into a trimmed single-line string bounded to
/// `MAX_CHAT_TITLE_CHARS` so tab labels and sidebar rows stay compact.
pub fn normalize_chat_title(raw: &str) -> String {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(MAX_CHAT_TITLE_CHARS).collect()
}

/// Returns whether a prompt contains non-command subject text suitable for generating a chat title.
/// Leading slash commands invoke harness operations and are skipped for title generation.
pub fn is_nameable_prompt_text(raw: &str) -> bool {
    let trimmed = raw.trim();
    !trimmed.is_empty() && !trimmed.starts_with('/')
}

/// Derives a compact fallback title from an opening user prompt when a harness title model
/// call cannot complete.
pub fn provisional_title_from_prompt(prompt: &str) -> Option<String> {
    let mut words = prompt.split_whitespace();
    let first = words.next()?;

    if first.starts_with('/') {
        return None;
    }

    let normalized = iter::once(first).chain(words).collect::<Vec<_>>().join(" ");
    let mut chars = normalized.chars();
    let prefix: String = chars.by_ref().take(PROVISIONAL_TITLE_MAX_CHARS).collect();

    if chars.next().is_none() {
        return Some(prefix);
    }

    let mut truncated: String = prefix
        .chars()
        .take(PROVISIONAL_TITLE_MAX_CHARS - 1)
        .collect();
    truncated.truncate(truncated.trim_end().len());
    truncated.push('…');

    Some(truncated)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PromptSubmission {
    pub text: String,
    pub images: Vec<PromptImagePayload>,
    pub references: Vec<FileReference>,
    pub title_prompt: Option<String>,
    pub async_question_replies: Option<Vec<AsyncQuestionAnswer>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SteerOutcome {
    /// Input was injected into the currently running turn without cancelling it.
    Steered,
    /// No active turn was running (e.g. the turn finished concurrently); caller should fall back
    /// to starting a new turn.
    NoActiveTurn,
    /// Provider or active turn kind does not support native mid-turn steering.
    Unsupported,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptStopReason {
    EndTurn,
    MaxTokens,
    Cancelled,
    Refusal,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromptOutcome {
    pub stop_reason: PromptStopReason,
    pub usage: Option<ContextUsage>,
}

/// Optional edge-normalized tool metadata supplied by harnesses on tool call start.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolCallNormalizedMeta {
    pub input_summary: Option<String>,
    pub local_image_paths: Vec<String>,
    pub mcp_target: Option<McpToolTarget>,
    pub is_internal_progress: Option<bool>,
    pub focus_label: Option<String>,
}

impl ToolCallNormalizedMeta {
    pub fn with_input_summary(mut self, summary: Option<String>) -> Self {
        self.input_summary = summary;
        self
    }

    pub fn with_local_image_paths(mut self, paths: Vec<String>) -> Self {
        self.local_image_paths = paths;
        self
    }

    pub fn with_mcp_target(mut self, target: Option<McpToolTarget>) -> Self {
        self.mcp_target = target;
        self
    }

    pub fn with_internal_progress(mut self, is_internal_progress: bool) -> Self {
        self.is_internal_progress = Some(is_internal_progress);
        self
    }

    pub fn with_focus_label(mut self, label: Option<String>) -> Self {
        self.focus_label = label;
        self
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolCallUpdateData {
    pub tool_call_id: ToolCallId,
    pub name: Option<String>,
    pub title: Option<String>,
    pub tool_type: Option<ToolCallType>,
    pub status: Option<ToolCallStatus>,
    pub locations: Vec<ToolLocation>,
    pub diffs: Vec<ToolDiff>,
    pub images: Vec<InlineImageSource>,
    pub input_text: Option<String>,
    pub output_text: Option<String>,
    pub exit_code: Option<i32>,
    pub input_summary: Option<String>,
    pub local_image_paths: Vec<String>,
    pub mcp_target: Option<McpToolTarget>,
    pub is_internal_progress: Option<bool>,
    pub focus_label: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TurnUsageMetricsScope {
    #[default]
    Step,
    Turn,
    /// Whole-session cumulative totals from host projections (e.g. DSH `tokenUsage` / `sessionStats`).
    Session,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TurnUsageMetricsSample {
    pub scope: TurnUsageMetricsScope,
    pub call_id: Option<String>,
    pub total_input_tokens: Option<u64>,
    pub cached_read_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub decode_ms: Option<u64>,
    pub cumulative_output_tokens: Option<u64>,
    pub thought_tokens: Option<u64>,
    pub api_ttft_ms: Option<u64>,
}

/// Incremental patch emitted by drivers to create or update a subagent summary without
/// overwriting previously captured fields (such as `started_at_ms`, `label`, or `model`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SubagentDelta {
    pub subagent_id: SubagentId,
    pub parent_subagent_id: Option<SubagentId>,
    pub turn: Option<u32>,
    pub label: Option<String>,
    pub agent_type: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub status: Option<SubagentStatus>,
    pub started_at_ms: Option<u64>,
    pub settled_at_ms: Option<u64>,
    pub tokens: Option<u64>,
    pub tool_count: Option<u32>,

    /// `Unchanged` preserves the existing operation; `Clear` removes it; `Set(op)` replaces it.
    pub current_operation: FieldPatch<SubagentOperation>,

    pub last_message: Option<String>,
    pub error: Option<String>,
    pub is_background: Option<bool>,
    pub can_stop: Option<bool>,
    pub has_transcript: Option<bool>,
    pub initial_prompt: Option<String>,
    pub reopen: bool,
}

impl SubagentDelta {
    pub fn new(subagent_id: impl Into<SubagentId>) -> Self {
        Self {
            subagent_id: subagent_id.into(),
            ..Self::default()
        }
    }

    pub fn with_parent(mut self, parent: Option<SubagentId>) -> Self {
        self.parent_subagent_id = parent;
        self
    }

    pub fn with_label(mut self, label: Option<String>) -> Self {
        self.label = label;
        self
    }

    pub fn with_agent_type(mut self, agent_type: Option<String>) -> Self {
        self.agent_type = agent_type;
        self
    }

    pub fn with_model(mut self, model: Option<String>) -> Self {
        self.model = model;
        self
    }

    pub fn with_effort(mut self, effort: Option<String>) -> Self {
        self.effort = effort;
        self
    }

    pub fn with_status(mut self, status: SubagentStatus) -> Self {
        self.status = Some(status);
        self
    }

    pub fn with_opt_status(mut self, status: Option<SubagentStatus>) -> Self {
        self.status = status;
        self
    }

    pub fn with_started_at(mut self, started_at_ms: Option<u64>) -> Self {
        self.started_at_ms = started_at_ms;
        self
    }

    pub fn with_settled_at(mut self, settled_at_ms: Option<u64>) -> Self {
        self.settled_at_ms = settled_at_ms;
        self
    }

    pub fn with_tokens(mut self, tokens: Option<u64>) -> Self {
        self.tokens = tokens;
        self
    }

    pub fn with_tool_count(mut self, tool_count: Option<u32>) -> Self {
        self.tool_count = tool_count;
        self
    }

    pub fn with_operation(mut self, operation: FieldPatch<SubagentOperation>) -> Self {
        self.current_operation = operation;
        self
    }

    pub fn with_tool_operation(
        mut self,
        tool_name: impl Into<String>,
        summary: Option<String>,
    ) -> Self {
        self.current_operation = FieldPatch::Set(SubagentOperation {
            tool_name: tool_name.into(),
            summary,
        });
        self
    }

    pub fn clear_operation(mut self) -> Self {
        self.current_operation = FieldPatch::Clear;
        self
    }

    pub fn with_last_message(mut self, message: Option<String>) -> Self {
        self.last_message = message;
        self
    }

    pub fn with_error(mut self, error: Option<String>) -> Self {
        self.error = error;
        self
    }

    pub fn with_background(mut self, is_background: bool) -> Self {
        self.is_background = Some(is_background);
        self
    }

    pub fn with_can_stop(mut self, can_stop: bool) -> Self {
        self.can_stop = Some(can_stop);
        self
    }

    pub fn with_has_transcript(mut self, has_transcript: bool) -> Self {
        self.has_transcript = Some(has_transcript);
        self
    }

    pub fn with_initial_prompt(mut self, prompt: Option<String>) -> Self {
        self.initial_prompt = prompt;
        self
    }

    pub fn with_reopen(mut self, reopen: bool) -> Self {
        self.reopen = reopen;
        self
    }

    /// Marks the subagent as settled with a terminal status, clearing the active operation
    /// and disabling stop actions.
    pub fn settle(mut self, status: SubagentStatus, settled_at_ms: u64) -> Self {
        self.status = Some(status);
        self.settled_at_ms = Some(settled_at_ms);
        self.current_operation = FieldPatch::Clear;
        self.can_stop = Some(false);
        self
    }
}

/// Shared transcript stream mutation consumed by both main chats and subagent streams.
#[derive(Clone, Debug)]
pub enum TranscriptEvent {
    UserMessage {
        text: String,
        images: Vec<InlineImageSource>,
        async_question_replies: Option<Vec<AsyncQuestionAnswer>>,
        created_at_ms: Option<u64>,
    },
    AssistantTextDelta(String),
    AssistantImage(InlineImageSource),
    ThoughtTextDelta(String),
    ToolCallStarted {
        tool_call_id: ToolCallId,
        name: String,
        title: String,
        tool_kind: ToolCallType,
        status: ToolCallStatus,
        locations: Vec<ToolLocation>,
        input_text: Option<String>,
        normalized: ToolCallNormalizedMeta,
    },
    ToolCallUpdated(ToolCallUpdateData),
    Notice {
        level: NoticeLevel,
        message: String,
    },
}

/// Target transcript stream for a [`ClientEvent::Transcript`] event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TranscriptTarget {
    Main,
    Subagent {
        subagent_id: SubagentId,
        parent_subagent_id: Option<SubagentId>,
    },
}

/// Emits a `TranscriptEvent` to either the main chat event stream or a subagent transcript stream.
pub fn emit_transcript_event(
    events_tx: &mpsc::UnboundedSender<ClientEvent>,
    target: &TranscriptTarget,
    event: TranscriptEvent,
) {
    if matches!(target, TranscriptTarget::Main)
        && matches!(
            event,
            TranscriptEvent::UserMessage { .. } | TranscriptEvent::Notice { .. }
        )
    {
        return;
    }

    let _ = events_tx.send(ClientEvent::Transcript {
        target: target.clone(),
        event,
    });
}

/// Historical transcript payload loaded on demand when inspecting a subagent.
#[derive(Clone, Debug, Default)]
pub struct LoadedSubagentHistory {
    pub events: Vec<TranscriptEvent>,
    pub summary_patch: Option<SubagentDelta>,
    pub refresh_on_reopen: bool,
}

/// Payload for upserting an inline Plan/Document artifact card into the chat transcript.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArtifactUpsertData {
    pub artifact_id: String,
    pub artifact_type: ArtifactType,
    pub title: String,
    pub summary: Option<String>,
    pub path: Option<String>,
    pub request_feedback: bool,
    pub status: ArtifactStatus,
}

/// Raw usage snapshot read from a live Claude Code control channel (`get_usage`).
#[derive(Clone, Debug)]
pub struct ClaudeUsageProbeData {
    pub response: Option<Value>,
    pub account: Option<Value>,
}

/// Live provider rate-limit update observed mid-turn on an active agent connection.
#[derive(Clone, Debug)]
pub enum LiveRateLimitEvent {
    Claude {
        rate_limit_info: Value,
        account: Option<Value>,
    },
    Codex {
        rate_limits: Value,
        account: Option<Value>,
    },
}

/// Out-of-band telemetry sink allowing concrete provider clients to report
/// live rate-limit updates directly without routing them through chat event streams.
pub trait ProviderTelemetrySink: Send + Sync {
    fn record_live_rate_limit(&self, provider_id: ProviderId, event: LiveRateLimitEvent);

    /// Receives a harness-normalized live quota update for `provider_id`.
    fn record_live_quota(&self, _provider_id: ProviderId, _update: NormalizedQuotaUpdate) {}
}

/// Cloneable, provider-bound handle to a [`ProviderTelemetrySink`].
#[derive(Clone)]
pub struct ProviderTelemetryHandle {
    provider_id: ProviderId,
    sink: Arc<dyn ProviderTelemetrySink>,
}

impl ProviderTelemetryHandle {
    pub fn new(provider_id: ProviderId, sink: Arc<dyn ProviderTelemetrySink>) -> Self {
        Self { provider_id, sink }
    }

    pub fn record_live_rate_limit(&self, event: LiveRateLimitEvent) {
        self.sink
            .record_live_rate_limit(self.provider_id.clone(), event);
    }

    pub fn record_live_quota(&self, update: NormalizedQuotaUpdate) {
        self.sink
            .record_live_quota(self.provider_id.clone(), update);
    }
}

impl fmt::Debug for ProviderTelemetryHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderTelemetryHandle")
            .field("provider_id", &self.provider_id)
            .finish_non_exhaustive()
    }
}

/// How [`AgentClient::open_session`] initializes a backend session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpenSessionMode {
    Start,
    Load(ExternalChatId),
    Resume(ExternalChatId),
    Fork(ExternalChatId),
}

/// Unified session-opening parameters passed to [`AgentClient::open_session`].
#[derive(Clone, Debug)]
pub struct OpenSessionRequest {
    pub mode: OpenSessionMode,
    pub cwd: String,
    pub additional_dirs: Vec<String>,
    pub mcp_servers: Vec<McpServerConfig>,
}

impl OpenSessionRequest {
    pub fn start(
        cwd: String,
        additional_dirs: Vec<String>,
        mcp_servers: Vec<McpServerConfig>,
    ) -> Self {
        Self {
            mode: OpenSessionMode::Start,
            cwd,
            additional_dirs,
            mcp_servers,
        }
    }

    pub fn with_mode(
        mode: OpenSessionMode,
        cwd: String,
        additional_dirs: Vec<String>,
        mcp_servers: Vec<McpServerConfig>,
    ) -> Self {
        Self {
            mode,
            cwd,
            additional_dirs,
            mcp_servers,
        }
    }
}

/// Normalized runtime event stream emitted by every `AgentClient` implementation.
pub enum ClientEvent {
    Transcript {
        target: TranscriptTarget,
        event: TranscriptEvent,
    },
    ToolInputDelta {
        delta: String,
    },
    PlanUpdated(Vec<PlanStep>),
    TurnFocusUpdated {
        label: Option<String>,
    },
    ArtifactUpserted(ArtifactUpsertData),
    CommandsUpdated(Vec<SlashCommand>),
    ConfigOptionsUpdated(Vec<ChatConfigOption>),
    ModeChanged {
        mode_id: String,
    },
    SessionInfoUpdated {
        title: Option<String>,
        updated_at_ms: Option<u64>,
    },
    UsageUpdated(ContextUsage),
    ContextCompositionUpdated(Option<ContextComposition>),
    SessionStatsUpdated(ChatSessionStats),
    TurnUsageMetrics(TurnUsageMetricsSample),
    SubagentUpserted(SubagentDelta),
    SubagentRebound {
        from_subagent_id: SubagentId,
        to_subagent_id: SubagentId,
    },
    BackgroundTaskUpserted(BackgroundTask),
    BackgroundTaskRebound {
        from_task_id: BackgroundTaskId,
        to_task_id: BackgroundTaskId,
    },
    PermissionRequested {
        prompt: PermissionPrompt,
        responder: oneshot::Sender<PermissionDecision>,
    },
    QuestionRequested {
        prompt: QuestionPrompt,
        responder: oneshot::Sender<QuestionDecision>,
    },
    AsyncQuestionMessage {
        message_id: String,
        text: String,
        prompt: QuestionPrompt,
    },
    AsyncQuestionsAnswered {
        question_item_ids: Vec<String>,
    },
    UrlRequested {
        prompt: UrlPrompt,
        responder: oneshot::Sender<UrlDecision>,
    },
    UrlCompleted {
        elicitation_id: String,
    },
    TurnCheckpointRecorded {
        ty: TurnCheckpointType,
        id: String,
    },
    ContextCompacted {
        message: Option<String>,
    },
    Disconnected {
        reason: String,
    },
}

impl ClientEvent {
    pub fn main_transcript(event: TranscriptEvent) -> Self {
        Self::Transcript {
            target: TranscriptTarget::Main,
            event,
        }
    }

    pub fn subagent_transcript(
        subagent_id: SubagentId,
        parent_subagent_id: Option<SubagentId>,
        event: TranscriptEvent,
    ) -> Self {
        Self::Transcript {
            target: TranscriptTarget::Subagent {
                subagent_id,
                parent_subagent_id,
            },
            event,
        }
    }
}

/// Whether an external OS process tree belongs exclusively to one chat or is shared across a pool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProcessOwnership {
    Exclusive,
    SharedPool { pool_key: String, label: String },
}

/// Non-owning handle to an external process tree associated with a live chat client.
#[derive(Clone)]
pub struct OwnedProcessTree {
    pub tracker: ProcessTracker,
    pub ownership: ProcessOwnership,
}

/// Unified async interface implemented by ACP, Claude, Codex, and DSH provider clients.
pub trait AgentClient: Send + Sync {
    fn initialize(&self) -> BoxFuture<'_, Result<InitializeOutcome, ChatError>>;

    fn open_session(
        &self,
        request: OpenSessionRequest,
    ) -> BoxFuture<'_, Result<ChatSessionStart, ChatError>>;

    fn list_chats(
        &self,
        cwd: Option<String>,
    ) -> BoxFuture<'_, Result<Vec<ListedExternalChat>, ChatError>>;

    fn send_prompt(
        &self,
        external_chat_id: ExternalChatId,
        submission: PromptSubmission,
    ) -> BoxFuture<'_, Result<PromptOutcome, ChatError>>;

    /// Injects user input into an already-running turn without cancelling it when the provider
    /// supports native mid-turn steering (e.g., Codex `turn/steer`).
    fn steer_turn(
        &self,
        _external_chat_id: ExternalChatId,
        _submission: PromptSubmission,
    ) -> BoxFuture<'_, Result<SteerOutcome, ChatError>> {
        Box::pin(async move { Ok(SteerOutcome::Unsupported) })
    }

    fn cancel_turn(&self, external_chat_id: ExternalChatId)
    -> BoxFuture<'_, Result<(), ChatError>>;

    fn set_mode(
        &self,
        external_chat_id: ExternalChatId,
        mode_id: String,
    ) -> BoxFuture<'_, Result<(), ChatError>>;

    fn set_config_option(
        &self,
        external_chat_id: ExternalChatId,
        config_id: String,
        value: String,
    ) -> BoxFuture<'_, Result<Vec<ChatConfigOption>, ChatError>>;

    fn rewind_chat(
        &self,
        _request: RewindChatRequest,
    ) -> BoxFuture<'_, Result<RewindChatOutcome, ChatError>> {
        Box::pin(async move {
            Err(ChatError::invalid_request(
                "Native rewind is not supported by this provider",
            ))
        })
    }

    fn stop_subagent(
        &self,
        _external_chat_id: ExternalChatId,
        _subagent_id: SubagentId,
    ) -> BoxFuture<'_, Result<SubagentStopOutcome, ChatError>> {
        Box::pin(async move { Ok(SubagentStopOutcome::Unsupported) })
    }

    fn stop_background_task(
        &self,
        _external_chat_id: ExternalChatId,
        _task_id: BackgroundTaskId,
    ) -> BoxFuture<'_, Result<SubagentStopOutcome, ChatError>> {
        Box::pin(async move { Ok(SubagentStopOutcome::Unsupported) })
    }

    fn load_subagent_history(
        &self,
        _external_chat_id: ExternalChatId,
        _subagent_id: SubagentId,
    ) -> BoxFuture<'_, Result<Option<LoadedSubagentHistory>, ChatError>> {
        Box::pin(async move { Ok(None) })
    }

    /// Reconciles provider-managed background tasks and subagents (such as Antigravity brain files)
    /// before settling a turn or while waiting for background work to finish.
    fn poll_background_work(&self, _external_chat_id: ExternalChatId) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }

    /// Synchronizes a user-authored conversation rename to the provider harness when supported.
    fn rename_session(
        &self,
        _external_chat_id: ExternalChatId,
        _title: String,
    ) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }

    /// Probes live subscription quota over an already-connected control channel when supported.
    fn probe_live_quota(&self) -> BoxFuture<'_, Option<QuotaProbeOutcome>> {
        Box::pin(async { None })
    }

    /// Reads live Claude subscription usage limits over an already-connected control channel.
    fn read_claude_usage(&self) -> BoxFuture<'_, Result<Option<ClaudeUsageProbeData>, ChatError>> {
        Box::pin(async move { Ok(None) })
    }

    /// Returns external OS process trees currently associated with this client.
    fn process_trees(&self) -> Vec<OwnedProcessTree> {
        Vec::new()
    }

    fn close(&self) -> BoxFuture<'_, ()>;
}

pub type SharedAgentClient = Arc<dyn AgentClient>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientIdentity {
    pub name: String,
    pub version: String,
}

impl ClientIdentity {
    pub fn new(name: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            version: version.into(),
        }
    }
}

impl Default for ClientIdentity {
    fn default() -> Self {
        Self::new("NiuMaDev", "0.0.0")
    }
}
