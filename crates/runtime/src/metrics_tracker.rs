//! Per-turn latency (TTFT), prompt-cache hit rate, and active-generation throughput tracking.

use std::collections::HashMap;

use nmt_protocol::chat::{ChatTurnMetrics, TurnOutcome};
use serde_json::{Map, Value};

use crate::agent_client::{TurnUsageMetricsSample, TurnUsageMetricsScope};

pub const LAST_TURN_METRICS_META_KEY: &str = "lastTurnMetrics";
pub const DEFAULT_METRICS_EMIT_THROTTLE_MS: u64 = 400;

const IDLE_BURST_GAP_MS: u64 = 2_000;
const MIN_STREAMING_TOKENS_FOR_RATE: u64 = 3;
const MIN_GENERATION_MS_FOR_RATE: u64 = 150;

/// Action returned by `SessionMetricsTracker` to tell `ActiveChat` whether to publish immediately
/// or arm a single coalesced wakeup timer.
#[derive(Clone, Debug, PartialEq)]
pub enum MetricsUpdate {
    None,
    EmitNow(Option<ChatTurnMetrics>),
    ScheduleAfterMs(u64),
}

/// Fast, allocation-free token estimator used while streaming before the provider reports final
/// `output_tokens` (or when an ACP agent omits token counts).
///
/// Treats CJK/full-width code points as ~0.55 tokens and ASCII/Latin characters as ~0.25 tokens.
pub fn estimate_token_count(text: &str) -> f64 {
    if text.is_empty() {
        return 0.0;
    }

    let mut estimate = 0.0;

    for ch in text.chars() {
        let code = ch as u32;

        if matches!(
            code,
            0x3000..=0x9fff | 0xac00..=0xd7af | 0xf900..=0xfaff | 0xff00..=0xffef
        ) {
            estimate += 0.55;
        } else {
            estimate += 0.25;
        }
    }

    estimate
}

/// Parses previously persisted settled turn metrics from `ChatRecord.backend_meta`.
pub fn parse_cached_turn_metrics(backend_meta: &Map<String, Value>) -> Option<ChatTurnMetrics> {
    let raw = backend_meta.get(LAST_TURN_METRICS_META_KEY)?;

    let mut parsed: ChatTurnMetrics = serde_json::from_value(raw.clone()).ok()?;

    parsed.streaming = false;

    if parsed.cache_hit_rate.is_some_and(|rate| !rate.is_finite()) {
        parsed.cache_hit_rate = None;
    }

    if parsed.tokens_per_sec.is_some_and(|tps| !tps.is_finite()) {
        parsed.tokens_per_sec = None;
    }

    Some(parsed)
}

/// Writes or clears settled turn metrics in `ChatRecord.backend_meta`.
pub fn write_cached_turn_metrics(
    backend_meta: &mut Map<String, Value>,
    metrics: Option<&ChatTurnMetrics>,
) {
    let Some(metrics) = metrics else {
        backend_meta.remove(LAST_TURN_METRICS_META_KEY);

        return;
    };

    let mut settled = metrics.clone();

    settled.streaming = false;

    if let Ok(value) = serde_json::to_value(settled) {
        backend_meta.insert(LAST_TURN_METRICS_META_KEY.to_string(), value);
    }
}

struct ActiveTurnState {
    turn: u32,
    started_at_ms: u64,
    first_output_at_ms: Option<u64>,
    ttft_ms: Option<u64>,
    api_ttft_ms: Option<u64>,
    active_burst_start_ms: Option<u64>,
    last_chunk_at_ms: Option<u64>,
    accumulated_generation_ms: u64,
    estimated_output_tokens: f64,
    pending_step_estimated_tokens: f64,
    step_output_by_call_id: HashMap<String, u64>,
    unkeyed_step_output_tokens: u64,
    exact_turn_output_tokens: Option<u64>,
    turn_start_cumulative_output_tokens: Option<u64>,
    cache_hit_rate: Option<f64>,
    cached_read_tokens: Option<u64>,
    cache_write_tokens: Option<u64>,
    total_input_tokens: Option<u64>,
}

/// Tracks per-turn TTFT, prompt-cache hit rate, and active-generation token/s while excluding
/// tool execution and permission-approval wait windows from generation throughput.
pub struct SessionMetricsTracker {
    throttle_ms: u64,
    settled_metrics: Option<ChatTurnMetrics>,
    active_turn: Option<ActiveTurnState>,
    last_known_cumulative_output_tokens: Option<u64>,
    last_emitted_at_ms: u64,
}

impl SessionMetricsTracker {
    pub fn new(initial_metrics: Option<ChatTurnMetrics>) -> Self {
        Self::with_throttle(initial_metrics, DEFAULT_METRICS_EMIT_THROTTLE_MS)
    }

    pub fn with_throttle(initial_metrics: Option<ChatTurnMetrics>, throttle_ms: u64) -> Self {
        Self {
            throttle_ms,
            settled_metrics: initial_metrics.map(|mut metrics| {
                metrics.streaming = false;

                metrics
            }),
            active_turn: None,
            last_known_cumulative_output_tokens: None,
            last_emitted_at_ms: 0,
        }
    }

    pub fn last_settled_metrics(&self) -> Option<&ChatTurnMetrics> {
        self.settled_metrics.as_ref()
    }

    pub fn clear_settled_metrics(&mut self) -> MetricsUpdate {
        if self.active_turn.is_some() || self.settled_metrics.is_none() {
            return MetricsUpdate::None;
        }

        self.settled_metrics = None;

        MetricsUpdate::EmitNow(None)
    }

    pub fn snapshot(&self, now_ms: u64) -> Option<ChatTurnMetrics> {
        if let Some(active) = self.active_turn.as_ref() {
            Some(build_snapshot(active, true, now_ms))
        } else {
            self.settled_metrics.clone()
        }
    }

    pub fn begin_turn(&mut self, turn: u32, started_at_ms: u64) -> MetricsUpdate {
        if self.active_turn.is_some() {
            return MetricsUpdate::None;
        }

        let active = ActiveTurnState {
            turn,
            started_at_ms,
            first_output_at_ms: None,
            ttft_ms: None,
            api_ttft_ms: None,
            active_burst_start_ms: None,
            last_chunk_at_ms: None,
            accumulated_generation_ms: 0,
            estimated_output_tokens: 0.0,
            pending_step_estimated_tokens: 0.0,
            step_output_by_call_id: HashMap::new(),
            unkeyed_step_output_tokens: 0,
            exact_turn_output_tokens: None,
            turn_start_cumulative_output_tokens: self.last_known_cumulative_output_tokens,
            cache_hit_rate: None,
            cached_read_tokens: None,
            cache_write_tokens: None,
            total_input_tokens: None,
        };

        let snapshot = build_snapshot(&active, true, started_at_ms);

        self.active_turn = Some(active);
        self.last_emitted_at_ms = started_at_ms;

        MetricsUpdate::EmitNow(Some(snapshot))
    }

    pub fn record_model_text_chunk(&mut self, text: &str, timestamp_ms: u64) -> MetricsUpdate {
        let Some(active) = self.active_turn.as_mut() else {
            return MetricsUpdate::None;
        };

        if text.is_empty() {
            return MetricsUpdate::None;
        }

        let mut emit_immediately = false;

        if active.first_output_at_ms.is_none() {
            active.first_output_at_ms = Some(timestamp_ms);
            active.ttft_ms = Some(timestamp_ms.saturating_sub(active.started_at_ms));
            emit_immediately = true;
        }

        if active.active_burst_start_ms.is_none() {
            active.active_burst_start_ms = Some(timestamp_ms);
        } else if let Some(last_chunk) = active.last_chunk_at_ms
            && timestamp_ms.saturating_sub(last_chunk) > IDLE_BURST_GAP_MS
        {
            if let Some(burst_start) = active.active_burst_start_ms {
                active.accumulated_generation_ms = active
                    .accumulated_generation_ms
                    .saturating_add(last_chunk.saturating_sub(burst_start));
            }

            active.active_burst_start_ms = Some(timestamp_ms);
        }

        active.last_chunk_at_ms = Some(timestamp_ms);

        let chunk_estimate = estimate_token_count(text);

        active.estimated_output_tokens += chunk_estimate;
        active.pending_step_estimated_tokens += chunk_estimate;

        if emit_immediately {
            let snapshot = build_snapshot(active, true, timestamp_ms);

            self.last_emitted_at_ms = timestamp_ms;

            return MetricsUpdate::EmitNow(Some(snapshot));
        }

        let elapsed = timestamp_ms.saturating_sub(self.last_emitted_at_ms);

        if elapsed >= self.throttle_ms {
            let snapshot = build_snapshot(active, true, timestamp_ms);

            self.last_emitted_at_ms = timestamp_ms;

            MetricsUpdate::EmitNow(Some(snapshot))
        } else {
            MetricsUpdate::ScheduleAfterMs(self.throttle_ms.saturating_sub(elapsed).max(16))
        }
    }

    pub fn flush_scheduled(&mut self, now_ms: u64) -> MetricsUpdate {
        let Some(active) = self.active_turn.as_ref() else {
            return MetricsUpdate::None;
        };

        let snapshot = build_snapshot(active, true, now_ms);

        self.last_emitted_at_ms = now_ms;

        MetricsUpdate::EmitNow(Some(snapshot))
    }

    pub fn record_tool_call_activity(&mut self, timestamp_ms: u64) -> MetricsUpdate {
        let Some(active) = self.active_turn.as_mut() else {
            return MetricsUpdate::None;
        };

        let mut emit_immediately = false;

        if active.first_output_at_ms.is_none() {
            active.first_output_at_ms = Some(timestamp_ms);
            active.ttft_ms = Some(timestamp_ms.saturating_sub(active.started_at_ms));
            emit_immediately = true;
        }

        pause_active_burst(active, timestamp_ms);

        if emit_immediately {
            let snapshot = build_snapshot(active, true, timestamp_ms);

            self.last_emitted_at_ms = timestamp_ms;

            MetricsUpdate::EmitNow(Some(snapshot))
        } else {
            MetricsUpdate::None
        }
    }

    pub fn pause_generation(&mut self, timestamp_ms: u64) {
        if let Some(active) = self.active_turn.as_mut() {
            pause_active_burst(active, timestamp_ms);
        }
    }

    pub fn record_usage_sample(
        &mut self,
        sample: &TurnUsageMetricsSample,
        timestamp_ms: u64,
    ) -> MetricsUpdate {
        let Some(active) = self.active_turn.as_mut() else {
            if let Some(cumulative) = sample.cumulative_output_tokens {
                self.last_known_cumulative_output_tokens = Some(cumulative);
            }

            return MetricsUpdate::None;
        };

        if let Some(api_ttft_ms) = sample.api_ttft_ms {
            active.api_ttft_ms = Some(api_ttft_ms);
        }

        apply_input_cache_sample(active, sample);

        if let Some(next_cumulative) = apply_output_token_sample(active, sample) {
            self.last_known_cumulative_output_tokens = Some(next_cumulative);
        }

        let snapshot = build_snapshot(active, true, timestamp_ms);

        self.last_emitted_at_ms = timestamp_ms;

        MetricsUpdate::EmitNow(Some(snapshot))
    }

    pub fn settle_turn(&mut self, outcome: TurnOutcome, timestamp_ms: u64) -> MetricsUpdate {
        let Some(mut active) = self.active_turn.take() else {
            return MetricsUpdate::None;
        };

        pause_active_burst(&mut active, timestamp_ms);

        let had_signal = active.first_output_at_ms.is_some()
            || active.cache_hit_rate.is_some()
            || resolve_output_tokens(&active, false).0.is_some();

        // If cancelled or errored before receiving any model signal, restore the last settled
        // snapshot so transient failures do not wipe the previous turn's metrics.
        if outcome != TurnOutcome::Completed && !had_signal {
            self.last_emitted_at_ms = timestamp_ms;

            return MetricsUpdate::EmitNow(self.settled_metrics.clone());
        }

        let final_snapshot = build_snapshot(&active, false, timestamp_ms);

        self.settled_metrics = Some(final_snapshot.clone());
        self.last_emitted_at_ms = timestamp_ms;

        MetricsUpdate::EmitNow(Some(final_snapshot))
    }
}

fn compute_cache_hit_rate(
    total_input_tokens: Option<u64>,
    cached_read_tokens: Option<u64>,
) -> Option<f64> {
    let total = total_input_tokens.filter(|&count| count > 0)?;
    let cached = cached_read_tokens?;
    let ratio = cached as f64 / total as f64;

    ratio.is_finite().then(|| ratio.clamp(0.0, 1.0))
}

fn round_rate(tokens: u64, generation_ms: u64) -> f64 {
    let rate = tokens as f64 / (generation_ms as f64 / 1_000.0);

    (rate * 10.0).round() / 10.0
}

fn apply_input_cache_sample(active: &mut ActiveTurnState, sample: &TurnUsageMetricsSample) {
    if let Some(total_input) = sample.total_input_tokens
        && total_input > 0
    {
        active.total_input_tokens = Some(total_input);

        if let Some(cached_read) = sample.cached_read_tokens {
            let clamped = cached_read.min(total_input);

            active.cached_read_tokens = Some(clamped);
            active.cache_hit_rate = compute_cache_hit_rate(Some(total_input), Some(clamped));
        }

        if let Some(cache_write) = sample.cache_write_tokens {
            active.cache_write_tokens = Some(cache_write);
        }
    }
}

fn apply_output_token_sample(
    active: &mut ActiveTurnState,
    sample: &TurnUsageMetricsSample,
) -> Option<u64> {
    if let Some(cumulative) = sample.cumulative_output_tokens {
        let baseline = match active.turn_start_cumulative_output_tokens {
            Some(existing) => existing,
            None => match sample.output_tokens {
                Some(output) if cumulative >= output => cumulative - output,
                _ => 0,
            },
        };

        if active.turn_start_cumulative_output_tokens.is_none() {
            active.turn_start_cumulative_output_tokens = Some(baseline);
        }

        if cumulative >= baseline {
            active.exact_turn_output_tokens = Some(cumulative - baseline);
        } else if let Some(output) = sample.output_tokens {
            active.exact_turn_output_tokens = Some(output);
        }

        active.pending_step_estimated_tokens = 0.0;

        return Some(cumulative);
    }

    let output_tokens = sample.output_tokens?;

    if sample.scope == TurnUsageMetricsScope::Turn {
        active.exact_turn_output_tokens = Some(output_tokens);
        active.pending_step_estimated_tokens = 0.0;

        return None;
    }

    if let Some(call_id) = sample.call_id.as_deref()
        && !call_id.is_empty()
    {
        active
            .step_output_by_call_id
            .insert(call_id.to_string(), output_tokens);
    } else {
        active.unkeyed_step_output_tokens = active
            .unkeyed_step_output_tokens
            .saturating_add(output_tokens);
    }

    active.pending_step_estimated_tokens = 0.0;

    None
}

fn pause_active_burst(active: &mut ActiveTurnState, timestamp_ms: u64) {
    let Some(burst_start) = active.active_burst_start_ms.take() else {
        return;
    };

    let burst_end = match active.last_chunk_at_ms {
        Some(last_chunk) if timestamp_ms.saturating_sub(last_chunk) > IDLE_BURST_GAP_MS => {
            last_chunk
        }
        _ => timestamp_ms,
    };

    active.accumulated_generation_ms = active
        .accumulated_generation_ms
        .saturating_add(burst_end.saturating_sub(burst_start));
}

fn resolve_output_tokens(active: &ActiveTurnState, streaming: bool) -> (Option<u64>, bool) {
    let pending_estimate = if streaming {
        active.pending_step_estimated_tokens.round().max(0.0) as u64
    } else {
        0
    };

    if let Some(exact) = active.exact_turn_output_tokens
        && exact > 0
    {
        if pending_estimate > 0 {
            return (Some(exact.saturating_add(pending_estimate)), true);
        }

        return (Some(exact), false);
    }

    if !active.step_output_by_call_id.is_empty() {
        let sum: u64 = active.step_output_by_call_id.values().copied().sum();

        if sum > 0 {
            if pending_estimate > 0 {
                return (Some(sum.saturating_add(pending_estimate)), true);
            }

            return (Some(sum), false);
        }
    }

    if active.unkeyed_step_output_tokens > 0 {
        if pending_estimate > 0 {
            return (
                Some(
                    active
                        .unkeyed_step_output_tokens
                        .saturating_add(pending_estimate),
                ),
                true,
            );
        }

        return (Some(active.unkeyed_step_output_tokens), false);
    }

    let rounded_estimate = active.estimated_output_tokens.round().max(0.0) as u64;

    if rounded_estimate > 0 {
        return (Some(rounded_estimate), true);
    }

    (None, false)
}

fn build_snapshot(active: &ActiveTurnState, streaming: bool, now_ms: u64) -> ChatTurnMetrics {
    let live_burst_ms = match active.active_burst_start_ms {
        Some(burst_start) => {
            let burst_end = match active.last_chunk_at_ms {
                Some(last_chunk) if now_ms.saturating_sub(last_chunk) > IDLE_BURST_GAP_MS => {
                    last_chunk
                }
                _ => now_ms,
            };

            burst_end.saturating_sub(burst_start)
        }
        None => 0,
    };

    let raw_generation_ms = active
        .accumulated_generation_ms
        .saturating_add(live_burst_ms);

    let (output_tokens, estimated) = resolve_output_tokens(active, streaming);

    let mut tokens_per_sec = None;

    if let Some(tokens) = output_tokens
        && tokens > 0
    {
        let min_tokens = if streaming {
            MIN_STREAMING_TOKENS_FOR_RATE
        } else {
            1
        };

        if tokens >= min_tokens
            && raw_generation_ms > 0
            && (!streaming || raw_generation_ms >= MIN_GENERATION_MS_FOR_RATE)
        {
            tokens_per_sec = Some(round_rate(
                tokens,
                raw_generation_ms.max(MIN_GENERATION_MS_FOR_RATE),
            ));
        }
    }

    ChatTurnMetrics {
        turn: active.turn,
        ttft_ms: active.ttft_ms,
        api_ttft_ms: active.api_ttft_ms,
        cache_hit_rate: active.cache_hit_rate,
        cached_read_tokens: active.cached_read_tokens,
        cache_write_tokens: active.cache_write_tokens,
        total_input_tokens: active.total_input_tokens,
        output_tokens,
        generation_ms: (raw_generation_ms > 0).then_some(raw_generation_ms),
        tokens_per_sec,
        tokens_per_sec_estimated: tokens_per_sec.is_some() && estimated,
        streaming,
        updated_at_ms: now_ms,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::acp::normalize::extract_acp_prompt_usage_metrics;
    use crate::claude::normalize::extract_claude_turn_usage_metrics;
    use crate::codex::normalize::extract_codex_turn_usage_metrics;
    use crate::dsh::normalize::extract_dsh_assistant_usage_metrics;

    #[test]
    fn estimate_token_count_distinguishes_cjk_and_ascii() {
        assert_eq!(estimate_token_count(""), 0.0);
        assert!((estimate_token_count("abcd") - 1.0).abs() < 1e-6);
        assert!((estimate_token_count("你好世界") - 2.2).abs() < 1e-6);
    }

    #[test]
    fn tracker_excludes_tool_wait_and_uses_exact_usage_when_settled() {
        let mut tracker = SessionMetricsTracker::with_throttle(None, 400);

        let started = tracker.begin_turn(1, 1_000);

        let MetricsUpdate::EmitNow(Some(start_snap)) = started else {
            panic!("expected immediate start snapshot");
        };

        assert!(start_snap.streaming);
        assert_eq!(start_snap.ttft_ms, None);

        // First text chunk arrives at +500ms -> immediate TTFT emission.
        let first = tracker.record_model_text_chunk("Hello world!!", 1_500);

        let MetricsUpdate::EmitNow(Some(first_snap)) = first else {
            panic!("expected immediate first-token snapshot");
        };

        assert_eq!(first_snap.ttft_ms, Some(500));
        assert!(first_snap.streaming);

        // Streaming chunk 500ms later emits throttled estimated rate.
        let second = tracker.record_model_text_chunk(" more streaming text here", 2_000);

        let MetricsUpdate::EmitNow(Some(second_snap)) = second else {
            panic!("expected throttled emit after 500ms");
        };

        assert!(second_snap.tokens_per_sec.is_some());
        assert!(second_snap.tokens_per_sec_estimated);

        // Tool call starts at 2_500ms and runs for 20 seconds -> generation timer must pause.
        assert_eq!(
            tracker.record_tool_call_activity(2_500),
            MetricsUpdate::None
        );

        // Step usage arrives with cache hit breakdown and exact output tokens.
        let usage = tracker.record_usage_sample(
            &TurnUsageMetricsSample {
                scope: TurnUsageMetricsScope::Step,
                call_id: Some("msg-1".to_string()),
                total_input_tokens: Some(1_000),
                cached_read_tokens: Some(800),
                cache_write_tokens: Some(100),
                output_tokens: Some(50),
                cumulative_output_tokens: None,
                api_ttft_ms: Some(420),
            },
            22_500,
        );

        let MetricsUpdate::EmitNow(Some(usage_snap)) = usage else {
            panic!("expected immediate usage emit");
        };

        assert_eq!(usage_snap.api_ttft_ms, Some(420));
        assert_eq!(usage_snap.cached_read_tokens, Some(800));
        assert_eq!(usage_snap.cache_write_tokens, Some(100));
        assert_eq!(usage_snap.total_input_tokens, Some(1_000));
        assert_eq!(usage_snap.cache_hit_rate, Some(0.8));

        // Second generation burst lasts 1_000ms (22_500 -> 23_500).
        let _ = tracker.record_model_text_chunk("Final answer", 22_500);
        let _ = tracker.record_model_text_chunk(" complete.", 23_500);

        let _ = tracker.record_usage_sample(
            &TurnUsageMetricsSample {
                scope: TurnUsageMetricsScope::Turn,
                call_id: None,
                total_input_tokens: Some(1_000),
                cached_read_tokens: Some(800),
                cache_write_tokens: Some(100),
                output_tokens: Some(100),
                cumulative_output_tokens: None,
                api_ttft_ms: Some(420),
            },
            23_500,
        );

        let settled = tracker.settle_turn(TurnOutcome::Completed, 23_500);

        let MetricsUpdate::EmitNow(Some(final_snap)) = settled else {
            panic!("expected settled snapshot");
        };

        // Total active generation = 1_000ms (1_500..2_500) + 1_000ms (22_500..23_500) = 2_000ms.
        assert!(!final_snap.streaming);
        assert_eq!(final_snap.generation_ms, Some(2_000));
        assert_eq!(final_snap.output_tokens, Some(100));
        assert_eq!(final_snap.tokens_per_sec, Some(50.0));
        assert!(!final_snap.tokens_per_sec_estimated);
    }

    #[test]
    fn error_turn_without_signal_restores_previous_settled_metrics_and_roundtrips_meta() {
        let mut tracker = SessionMetricsTracker::new(None);

        let _ = tracker.begin_turn(1, 100);
        let _ = tracker.record_model_text_chunk("Hello world", 300);

        let MetricsUpdate::EmitNow(Some(first_settled)) =
            tracker.settle_turn(TurnOutcome::Completed, 1_300)
        else {
            panic!("expected settled turn 1");
        };

        let _ = tracker.begin_turn(2, 2_000);

        let restored = tracker.settle_turn(TurnOutcome::Error, 2_200);

        assert_eq!(
            restored,
            MetricsUpdate::EmitNow(Some(first_settled.clone()))
        );

        let mut meta = Map::new();

        write_cached_turn_metrics(&mut meta, tracker.last_settled_metrics());

        let parsed = parse_cached_turn_metrics(&meta).expect("persisted metrics");

        assert_eq!(parsed, first_settled);
        assert!(!parsed.streaming);
    }

    #[test]
    fn cumulative_output_tokens_subtract_previous_turn_baseline() {
        let mut tracker = SessionMetricsTracker::new(None);

        let _ = tracker.begin_turn(1, 1_000);
        let _ = tracker.record_model_text_chunk("Turn one", 1_200);

        let _ = tracker.record_usage_sample(
            &TurnUsageMetricsSample {
                scope: TurnUsageMetricsScope::Step,
                output_tokens: Some(40),
                cumulative_output_tokens: Some(40),
                ..TurnUsageMetricsSample::default()
            },
            2_200,
        );

        let _ = tracker.settle_turn(TurnOutcome::Completed, 2_200);

        let _ = tracker.begin_turn(2, 5_000);
        let _ = tracker.record_model_text_chunk("Turn two", 5_200);

        let _ = tracker.record_usage_sample(
            &TurnUsageMetricsSample {
                scope: TurnUsageMetricsScope::Step,
                output_tokens: Some(25),
                cumulative_output_tokens: Some(65),
                ..TurnUsageMetricsSample::default()
            },
            6_200,
        );

        let MetricsUpdate::EmitNow(Some(turn2)) =
            tracker.settle_turn(TurnOutcome::Completed, 6_200)
        else {
            panic!("expected turn 2 metrics");
        };

        assert_eq!(turn2.output_tokens, Some(25));
        assert!(!turn2.tokens_per_sec_estimated);
    }

    #[test]
    fn four_driver_usage_extractors_normalize_cache_and_output_samples() {
        let claude = extract_claude_turn_usage_metrics(
            TurnUsageMetricsScope::Turn,
            None,
            Some(&json!({
                "input_tokens": 120,
                "cache_creation_input_tokens": 80,
                "cache_read_input_tokens": 800,
                "output_tokens": 64
            })),
            Some(310),
        )
        .expect("claude sample");

        assert_eq!(claude.total_input_tokens, Some(1_000));
        assert_eq!(claude.cached_read_tokens, Some(800));
        assert_eq!(claude.cache_write_tokens, Some(80));
        assert_eq!(claude.output_tokens, Some(64));
        assert_eq!(claude.api_ttft_ms, Some(310));

        let codex = extract_codex_turn_usage_metrics(&json!({
            "last": {
                "inputTokens": 2_000,
                "cachedInputTokens": 1_500,
                "outputTokens": 0,
                "reasoningOutputTokens": 90
            },
            "total": {
                "outputTokens": 240
            }
        }))
        .expect("codex sample");

        assert_eq!(codex.total_input_tokens, Some(2_000));
        assert_eq!(codex.cached_read_tokens, Some(1_500));
        assert_eq!(codex.output_tokens, Some(90));
        assert_eq!(codex.cumulative_output_tokens, Some(240));

        let dsh = extract_dsh_assistant_usage_metrics(&json!({
            "stream": [
                {
                    "type": "chunk",
                    "chunk": {
                        "type": "usage",
                        "usage": {
                            "inputTokens": 300,
                            "cacheReadTokens": 600,
                            "cacheWriteTokens": 100,
                            "outputTokens": 45
                        }
                    }
                }
            ]
        }))
        .expect("dsh sample");

        assert_eq!(dsh.total_input_tokens, Some(1_000));
        assert_eq!(dsh.cached_read_tokens, Some(600));
        assert_eq!(dsh.cache_write_tokens, Some(100));
        assert_eq!(dsh.output_tokens, Some(45));

        // ACP agent reporting non-cached inputTokens separately from cachedReadTokens.
        let acp_additive = extract_acp_prompt_usage_metrics(&json!({
            "inputTokens": 200,
            "cachedReadTokens": 800,
            "outputTokens": 50,
            "thoughtTokens": 30,
            "totalTokens": 1_080
        }))
        .expect("acp additive sample");

        assert_eq!(acp_additive.total_input_tokens, Some(1_000));
        assert_eq!(acp_additive.cached_read_tokens, Some(800));
        assert_eq!(acp_additive.output_tokens, Some(80));

        // ACP agent reporting inputTokens inclusive of cachedReadTokens.
        let acp_inclusive = extract_acp_prompt_usage_metrics(&json!({
            "inputTokens": 1_000,
            "cachedReadTokens": 800,
            "outputTokens": 50,
            "totalTokens": 1_050
        }))
        .expect("acp inclusive sample");

        assert_eq!(acp_inclusive.total_input_tokens, Some(1_000));
        assert_eq!(acp_inclusive.cached_read_tokens, Some(800));
        assert_eq!(acp_inclusive.output_tokens, Some(50));
    }
}
