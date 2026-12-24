//! Data structures and query/summary helpers for the local Chat Recap dashboard.

use nmd_base::id::{ChatId, ProviderId, WorkspaceId};
use serde::{Deserialize, Serialize};

use crate::chat::ToolCallType;
use crate::provider::ProviderType;
use crate::workspace::{ChatLifecycle, ChatType};

pub const CHAT_RECAP_DEFAULT_TOP_SESSIONS_LIMIT: usize = 20;

/// Calendar granularity for a Chat Recap period.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecapGranularity {
    Day,
    #[default]
    Week,
    Month,
}

impl RecapGranularity {
    pub const ALL: [Self; 3] = [Self::Day, Self::Week, Self::Month];
}

/// Caller-supplied local-time sub-window (`[start_ms, end_ms)`) used to bucket activity charts
/// accurately across local timezones and daylight-saving transitions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecapBucketRange {
    pub key: String,
    pub label: String,
    pub start_ms: u64,
    pub end_ms: u64,
}

/// Parameters for a read-only local Chat Recap aggregation query.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatRecapQuery {
    pub granularity: RecapGranularity,
    /// Inclusive UTC epoch milliseconds start of the target period.
    pub start_ms: u64,
    /// Exclusive UTC epoch milliseconds end of the target period.
    pub end_ms: u64,
    /// Inclusive UTC epoch milliseconds start of the immediately preceding comparison period.
    pub prev_start_ms: u64,
    /// Exclusive UTC epoch milliseconds end of the immediately preceding comparison period.
    pub prev_end_ms: u64,
    /// Ordered hourly (for `Day`) or daily (for `Week`/`Month`) sub-windows covering `[start_ms, end_ms)`.
    pub buckets: Vec<RecapBucketRange>,
    /// Optional harness filter (`provider:<id>` or `kind:<provider_kind>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_filter: Option<String>,
    /// Optional workspace scope filter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<WorkspaceId>,
    /// Whether to include `bot_home` automated bot chats (defaults to `false`).
    #[serde(default)]
    pub include_bots: bool,
    /// Maximum number of top active sessions returned in `top_sessions`.
    #[serde(default = "default_top_sessions_limit")]
    pub top_sessions_limit: usize,
}

fn default_top_sessions_limit() -> usize {
    CHAT_RECAP_DEFAULT_TOP_SESSIONS_LIMIT
}

/// Aggregated headline metrics for a Chat Recap window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecapCoreSummary {
    pub prompt_count: u64,
    pub tool_call_count: u64,
    pub subagent_tool_call_count: u64,
    pub active_session_count: u64,
    pub new_session_count: u64,
    /// Unicode character count across `UserMessageItem.text`.
    pub input_chars: u64,
    /// Unicode character count across `AssistantMessageItem.text` (excluding `ThoughtItem`).
    pub output_chars: u64,
    /// Unicode character count across `ThoughtItem.text`.
    pub thought_chars: u64,
    pub attachment_count: u64,
    pub file_ref_count: u64,
    pub diff_added_lines: u64,
    pub diff_deleted_lines: u64,
    pub diff_file_count: u64,
    pub turn_completed_count: u64,
    pub turn_cancelled_count: u64,
    pub turn_error_count: u64,
    pub total_turn_duration_ms: u64,
    pub timed_turn_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub median_turn_duration_ms: Option<u64>,
    pub tool_completed_count: u64,
    pub tool_failed_count: u64,
    pub tool_cancelled_count: u64,
    pub subagent_count: u64,
    pub background_task_count: u64,
}

impl RecapCoreSummary {
    pub fn has_activity(&self) -> bool {
        self.prompt_count > 0
            || self.tool_call_count > 0
            || self.active_session_count > 0
            || self.new_session_count > 0
            || self.input_chars > 0
            || self.output_chars > 0
            || self.thought_chars > 0
    }

    pub fn tools_per_prompt(&self) -> Option<f64> {
        (self.prompt_count > 0).then(|| self.tool_call_count as f64 / self.prompt_count as f64)
    }

    pub fn avg_input_chars_per_prompt(&self) -> Option<u64> {
        (self.prompt_count > 0).then(|| self.input_chars / self.prompt_count)
    }

    pub fn output_input_ratio(&self) -> Option<f64> {
        (self.input_chars > 0 && self.output_chars > 0)
            .then(|| self.output_chars as f64 / self.input_chars as f64)
    }

    pub fn settled_tool_count(&self) -> u64 {
        self.tool_completed_count
            .saturating_add(self.tool_failed_count)
            .saturating_add(self.tool_cancelled_count)
    }

    pub fn tool_success_rate(&self) -> Option<f64> {
        let settled = self.settled_tool_count();

        (settled > 0).then(|| self.tool_completed_count as f64 / settled as f64)
    }

    pub fn total_turn_outcomes(&self) -> u64 {
        self.turn_completed_count
            .saturating_add(self.turn_cancelled_count)
            .saturating_add(self.turn_error_count)
    }

    pub fn turn_completion_rate(&self) -> Option<f64> {
        let total = self.total_turn_outcomes();

        (total > 0).then(|| self.turn_completed_count as f64 / total as f64)
    }

    pub fn total_text_chars(&self) -> u64 {
        self.input_chars
            .saturating_add(self.output_chars)
            .saturating_add(self.thought_chars)
    }

    pub fn total_diff_lines(&self) -> u64 {
        self.diff_added_lines
            .saturating_add(self.diff_deleted_lines)
    }
}

/// Core totals from the previous equivalent period used to render period-over-period delta badges.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecapPreviousSummary {
    pub prompt_count: u64,
    pub tool_call_count: u64,
    pub active_session_count: u64,
    pub input_chars: u64,
    pub output_chars: u64,
    pub diff_added_lines: u64,
    pub diff_deleted_lines: u64,
}

/// Activity metrics for a single hourly or daily chart bucket.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecapBucketPoint {
    pub key: String,
    pub label: String,
    pub prompt_count: u64,
    pub tool_call_count: u64,
    pub active_session_count: u64,
    pub input_chars: u64,
    pub output_chars: u64,
    pub thought_chars: u64,
}

impl RecapBucketPoint {
    pub fn total_interactions(&self) -> u64 {
        self.prompt_count.saturating_add(self.tool_call_count)
    }

    pub fn total_chars(&self) -> u64 {
        self.input_chars
            .saturating_add(self.output_chars)
            .saturating_add(self.thought_chars)
    }
}

/// Per-harness usage breakdown row (ranked by prompt count, then session count).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecapHarnessRow {
    pub filter_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<ProviderId>,
    pub provider_type: ProviderType,
    pub name: String,
    pub icon_key: String,
    pub prompt_count: u64,
    pub tool_call_count: u64,
    pub session_count: u64,
    pub input_chars: u64,
    pub output_chars: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_model: Option<String>,
}

/// Filter dropdown choice for a harness observed in the current scope.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecapHarnessOption {
    pub filter_key: String,
    pub provider_type: ProviderType,
    pub name: String,
    pub icon_key: String,
}

/// Filter dropdown choice for a workspace observed in the current scope.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecapWorkspaceOption {
    pub workspace_id: WorkspaceId,
    pub name: String,
    pub removed: bool,
}

/// Tool call breakdown aggregated by normalized `ToolCallType`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecapToolTypeRow {
    pub tool_type: ToolCallType,
    pub call_count: u64,
    pub failed_count: u64,
}

/// Top individual tool names ranked by invocation count.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecapToolNameRow {
    pub tool_name: String,
    pub tool_type: ToolCallType,
    pub call_count: u64,
    pub failed_count: u64,
}

/// Workspace usage breakdown ranked by prompt count, then tool call count.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecapWorkspaceRow {
    pub workspace_id: WorkspaceId,
    pub name: String,
    pub root_path: String,
    pub removed: bool,
    pub prompt_count: u64,
    pub tool_call_count: u64,
    pub session_count: u64,
    pub input_chars: u64,
    pub output_chars: u64,
    pub diff_added_lines: u64,
    pub diff_deleted_lines: u64,
}

/// Model usage breakdown ranked by prompt count, then session count.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecapModelRow {
    pub model_id: String,
    pub prompt_count: u64,
    pub session_count: u64,
    pub output_chars: u64,
}

/// Top active session entry in the selected period.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecapSessionRow {
    pub chat_id: ChatId,
    pub workspace_id: WorkspaceId,
    pub workspace_name: String,
    pub title: String,
    pub lifecycle: ChatLifecycle,
    pub chat_type: ChatType,
    pub provider_type: ProviderType,
    pub harness_name: String,
    pub harness_icon_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    pub prompt_count: u64,
    pub tool_call_count: u64,
    pub input_chars: u64,
    pub output_chars: u64,
    pub diff_added_lines: u64,
    pub diff_deleted_lines: u64,
    pub last_activity_ms: u64,
}

/// Historical backfill progress for `transcript_item_stats`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecapBackfillStatus {
    pub done: bool,
    pub indexed_items: u64,
    pub total_items: u64,
}

impl RecapBackfillStatus {
    pub fn progress_percent(&self) -> u32 {
        if self.done || self.total_items == 0 {
            return 100;
        }

        (((self.indexed_items.min(self.total_items) as f64 / self.total_items as f64) * 100.0)
            .round() as u32)
            .min(99)
    }
}

/// Full local Chat Recap query result rendered by the Settings dashboard.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatRecapSnapshot {
    pub granularity: RecapGranularity,
    pub start_ms: u64,
    pub end_ms: u64,
    pub summary: RecapCoreSummary,
    pub previous: RecapPreviousSummary,
    pub active_days: u32,
    pub longest_streak_days: u32,
    pub buckets: Vec<RecapBucketPoint>,
    /// Harness breakdown across the period (respects workspace & bot filters, ignores harness filter so cards stay comparable).
    pub harnesses: Vec<RecapHarnessRow>,
    pub available_harnesses: Vec<RecapHarnessOption>,
    pub available_workspaces: Vec<RecapWorkspaceOption>,
    pub tool_types: Vec<RecapToolTypeRow>,
    pub top_tools: Vec<RecapToolNameRow>,
    pub workspaces: Vec<RecapWorkspaceRow>,
    pub models: Vec<RecapModelRow>,
    pub top_sessions: Vec<RecapSessionRow>,
    pub backfill: RecapBackfillStatus,
    pub generated_at_ms: u64,
}

impl ChatRecapSnapshot {
    /// Returns whether two snapshots carry identical display data, ignoring `generated_at_ms`.
    pub fn content_eq(&self, other: &Self) -> bool {
        self.granularity == other.granularity
            && self.start_ms == other.start_ms
            && self.end_ms == other.end_ms
            && self.summary == other.summary
            && self.previous == other.previous
            && self.active_days == other.active_days
            && self.longest_streak_days == other.longest_streak_days
            && self.buckets == other.buckets
            && self.harnesses == other.harnesses
            && self.available_harnesses == other.available_harnesses
            && self.available_workspaces == other.available_workspaces
            && self.tool_types == other.tool_types
            && self.top_tools == other.top_tools
            && self.workspaces == other.workspaces
            && self.models == other.models
            && self.top_sessions == other.top_sessions
            && self.backfill == other.backfill
    }

    pub fn top_harness(&self) -> Option<&RecapHarnessRow> {
        self.harnesses.first()
    }

    pub fn peak_bucket(&self) -> Option<&RecapBucketPoint> {
        self.buckets
            .iter()
            .filter(|b| b.prompt_count > 0 || b.tool_call_count > 0 || b.total_chars() > 0)
            .max_by(|a, b| {
                a.prompt_count
                    .cmp(&b.prompt_count)
                    .then_with(|| a.tool_call_count.cmp(&b.tool_call_count))
                    .then_with(|| a.total_chars().cmp(&b.total_chars()))
            })
    }
}

/// Computes a rounded period-over-period percentage change (`-100..`), returning `None` when the
/// previous baseline is zero (avoiding misleading infinite percentages).
pub fn compute_delta_percent(current: u64, previous: u64) -> Option<i32> {
    if previous == 0 {
        return None;
    }

    let pct = ((current as f64 - previous as f64) / previous as f64) * 100.0;

    if !pct.is_finite() {
        return None;
    }

    Some(pct.round().clamp(-999.0, 9999.0) as i32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_core_summary_ratios_safely() {
        let empty = RecapCoreSummary::default();

        assert!(!empty.has_activity());
        assert_eq!(empty.tools_per_prompt(), None);
        assert_eq!(empty.output_input_ratio(), None);
        assert_eq!(empty.tool_success_rate(), None);
        assert_eq!(empty.turn_completion_rate(), None);

        let summary = RecapCoreSummary {
            prompt_count: 10,
            tool_call_count: 35,
            input_chars: 1_000,
            output_chars: 14_200,
            thought_chars: 5_000,
            tool_completed_count: 32,
            tool_failed_count: 2,
            tool_cancelled_count: 1,
            turn_completed_count: 9,
            turn_cancelled_count: 1,
            turn_error_count: 0,
            ..RecapCoreSummary::default()
        };

        assert!(summary.has_activity());
        assert_eq!(summary.tools_per_prompt(), Some(3.5));
        assert_eq!(summary.avg_input_chars_per_prompt(), Some(100));
        assert_eq!(summary.output_input_ratio(), Some(14.2));
        assert!((summary.tool_success_rate().unwrap() - (32.0 / 35.0)).abs() < 1e-9);
        assert_eq!(summary.turn_completion_rate(), Some(0.9));
        assert_eq!(summary.total_text_chars(), 20_200);
    }

    #[test]
    fn computes_delta_percent_with_zero_baseline_guard() {
        assert_eq!(compute_delta_percent(0, 0), None);
        assert_eq!(compute_delta_percent(10, 0), None);
        assert_eq!(compute_delta_percent(15, 10), Some(50));
        assert_eq!(compute_delta_percent(5, 10), Some(-50));
        assert_eq!(compute_delta_percent(10, 10), Some(0));
    }

    #[test]
    fn backfill_progress_percent_clamps_until_done() {
        let pending = RecapBackfillStatus {
            done: false,
            indexed_items: 999,
            total_items: 1000,
        };

        assert_eq!(pending.progress_percent(), 99);

        let done = RecapBackfillStatus {
            done: true,
            indexed_items: 500,
            total_items: 1000,
        };

        assert_eq!(done.progress_percent(), 100);
    }
}
