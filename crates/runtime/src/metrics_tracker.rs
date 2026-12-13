//! Per-turn latency (TTFT), prompt-cache hit rate, and active-generation throughput tracking.

use std::collections::HashMap;

use nmd_protocol::chat::{ChatBackendMeta, ChatTurnMetrics, TurnOutcome};

use crate::agent_client::{TurnUsageMetricsSample, TurnUsageMetricsScope};

pub const DEFAULT_METRICS_EMIT_THROTTLE_MS: u64 = 400;

const IDLE_BURST_GAP_MS: u64 = 2_000;
const MIN_STREAMING_TOKENS_FOR_RATE: u64 = 3;
const MIN_GENERATION_MS_FOR_RATE: u64 = 150;
const MIN_TTFT_MS_FOR_UNSTREAMED_FALLBACK: u64 = 1_000;
const UNSTREAMED_RATE_SANITY_THRESHOLD_TPS: f64 = 400.0;
const UNSTREAMED_TOKEN_RATIO_THRESHOLD: f64 = 3.0;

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

/// Parses previously persisted settled turn metrics from `ChatBackendMeta`.
pub fn parse_cached_turn_metrics(backend_meta: &ChatBackendMeta) -> Option<ChatTurnMetrics> {
    let mut parsed = backend_meta.last_turn_metrics.clone()?;

    parsed.streaming = false;

    if parsed.cache_hit_rate.is_some_and(|rate| !rate.is_finite()) {
        parsed.cache_hit_rate = None;
    }

    if parsed.tokens_per_sec.is_some_and(|tps| !tps.is_finite()) {
        parsed.tokens_per_sec = None;
    }

    Some(parsed)
}

/// Writes or clears settled turn metrics in `ChatBackendMeta`.
pub fn write_cached_turn_metrics(
    backend_meta: &mut ChatBackendMeta,
    metrics: Option<&ChatTurnMetrics>,
) {
    let Some(metrics) = metrics else {
        backend_meta.last_turn_metrics = None;

        return;
    };

    let mut settled = metrics.clone();

    settled.streaming = false;

    backend_meta.last_turn_metrics = Some(settled);
}

struct ActiveTurnState {
    turn: u32,
    started_at_ms: u64,
    first_output_at_ms: Option<u64>,
    first_output_was_tool_call: bool,
    had_tool_calls: bool,
    ttft_ms: Option<u64>,
    api_ttft_ms: Option<u64>,
    active_burst_start_ms: Option<u64>,
    last_chunk_at_ms: Option<u64>,
    accumulated_generation_ms: u64,
    external_wait_start_ms: Option<u64>,
    accumulated_external_wait_ms: u64,
    post_ttft_external_wait_ms: u64,
    estimated_output_tokens: f64,
    estimated_thought_tokens: f64,
    streamed_thought_chunks: u32,
    pending_step_estimated_tokens: f64,
    step_output_by_call_id: HashMap<String, u64>,
    unkeyed_step_output_tokens: u64,
    exact_turn_output_tokens: Option<u64>,
    exact_turn_thought_tokens: Option<u64>,
    reported_step_thought_tokens: u64,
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

    #[cfg(any(test, feature = "test-support"))]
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
            first_output_was_tool_call: false,
            had_tool_calls: false,
            ttft_ms: None,
            api_ttft_ms: None,
            active_burst_start_ms: None,
            last_chunk_at_ms: None,
            accumulated_generation_ms: 0,
            external_wait_start_ms: None,
            accumulated_external_wait_ms: 0,
            post_ttft_external_wait_ms: 0,
            estimated_output_tokens: 0.0,
            estimated_thought_tokens: 0.0,
            streamed_thought_chunks: 0,
            pending_step_estimated_tokens: 0.0,
            step_output_by_call_id: HashMap::new(),
            unkeyed_step_output_tokens: 0,
            exact_turn_output_tokens: None,
            exact_turn_thought_tokens: None,
            reported_step_thought_tokens: 0,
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
        self.record_generation_chunk(text, timestamp_ms, false)
    }

    pub fn record_thought_text_chunk(&mut self, text: &str, timestamp_ms: u64) -> MetricsUpdate {
        self.record_generation_chunk(text, timestamp_ms, true)
    }

    pub fn record_tool_input_chunk(&mut self, text: &str, timestamp_ms: u64) -> MetricsUpdate {
        self.record_generation_chunk(text, timestamp_ms, false)
    }

    fn record_generation_chunk(
        &mut self,
        text: &str,
        timestamp_ms: u64,
        is_thought: bool,
    ) -> MetricsUpdate {
        let Some(active) = self.active_turn.as_mut() else {
            return MetricsUpdate::None;
        };

        if text.is_empty() {
            return MetricsUpdate::None;
        }

        end_external_wait(active, timestamp_ms);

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

        if is_thought {
            active.streamed_thought_chunks = active.streamed_thought_chunks.saturating_add(1);
            active.estimated_thought_tokens += chunk_estimate;
        }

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

        active.had_tool_calls = true;

        let mut emit_immediately = false;

        if active.first_output_at_ms.is_none() {
            active.first_output_at_ms = Some(timestamp_ms);
            active.first_output_was_tool_call = true;
            active.ttft_ms = Some(timestamp_ms.saturating_sub(active.started_at_ms));
            emit_immediately = true;
        }

        pause_active_burst(active, timestamp_ms);
        begin_external_wait(active, timestamp_ms);

        if emit_immediately {
            let snapshot = build_snapshot(active, true, timestamp_ms);

            self.last_emitted_at_ms = timestamp_ms;

            MetricsUpdate::EmitNow(Some(snapshot))
        } else {
            MetricsUpdate::None
        }
    }

    pub fn set_external_wait(&mut self, waiting: bool, timestamp_ms: u64) {
        let Some(active) = self.active_turn.as_mut() else {
            return;
        };

        if waiting {
            pause_active_burst(active, timestamp_ms);
            begin_external_wait(active, timestamp_ms);
        } else {
            end_external_wait(active, timestamp_ms);
        }
    }

    pub fn pause_generation(&mut self, timestamp_ms: u64) {
        if let Some(active) = self.active_turn.as_mut() {
            pause_active_burst(active, timestamp_ms);
            begin_external_wait(active, timestamp_ms);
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
        end_external_wait(&mut active, timestamp_ms);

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
    if let Some(thought) = sample.thought_tokens {
        if sample.scope == TurnUsageMetricsScope::Turn {
            active.exact_turn_thought_tokens = Some(thought);
        } else {
            active.reported_step_thought_tokens = active.reported_step_thought_tokens.max(thought);
        }
    }

    if let Some(cumulative) = sample.cumulative_output_tokens {
        if active.turn_start_cumulative_output_tokens.is_none() {
            if let Some(output) = sample.output_tokens {
                let baseline = if active.turn > 1 && active.first_output_at_ms.is_none() {
                    cumulative
                } else {
                    cumulative.saturating_sub(output)
                };

                active.turn_start_cumulative_output_tokens = Some(baseline);
            } else if active.turn > 1 {
                active.turn_start_cumulative_output_tokens = Some(cumulative);

                return Some(cumulative);
            } else {
                active.turn_start_cumulative_output_tokens = Some(0);
            }
        }

        let baseline = active.turn_start_cumulative_output_tokens.unwrap_or(0);

        if cumulative >= baseline {
            let delta = cumulative - baseline;

            if delta > 0 || active.exact_turn_output_tokens.is_some() {
                active.exact_turn_output_tokens = Some(delta);
            }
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

fn begin_external_wait(active: &mut ActiveTurnState, timestamp_ms: u64) {
    if active.external_wait_start_ms.is_none() {
        active.external_wait_start_ms = Some(timestamp_ms);
    }
}

fn end_external_wait(active: &mut ActiveTurnState, timestamp_ms: u64) {
    let Some(wait_start) = active.external_wait_start_ms.take() else {
        return;
    };

    active.accumulated_external_wait_ms = active
        .accumulated_external_wait_ms
        .saturating_add(timestamp_ms.saturating_sub(wait_start));

    if let Some(first_output) = active.first_output_at_ms {
        let post_start = wait_start.max(first_output);

        active.post_ttft_external_wait_ms = active
            .post_ttft_external_wait_ms
            .saturating_add(timestamp_ms.saturating_sub(post_start));
    }
}

fn compute_wait_totals(active: &ActiveTurnState, now_ms: u64) -> (u64, u64) {
    let (live_total_wait, live_post_ttft_wait) = match active.external_wait_start_ms {
        Some(wait_start) => {
            let total = now_ms.saturating_sub(wait_start);

            let post = match active.first_output_at_ms {
                Some(first_output) => now_ms.saturating_sub(wait_start.max(first_output)),
                None => 0,
            };

            (total, post)
        }
        None => (0, 0),
    };

    (
        active
            .accumulated_external_wait_ms
            .saturating_add(live_total_wait),
        active
            .post_ttft_external_wait_ms
            .saturating_add(live_post_ttft_wait),
    )
}

fn unstreamed_thought_token_count(active: &ActiveTurnState) -> u64 {
    let reported_thought = active.exact_turn_thought_tokens.or_else(|| {
        (active.reported_step_thought_tokens > 0).then_some(active.reported_step_thought_tokens)
    });

    let Some(reported) = reported_thought.filter(|&count| count > 0) else {
        return 0;
    };

    if active.streamed_thought_chunks <= 1 {
        return reported;
    }

    let streamed_est = active.estimated_thought_tokens.round().max(0.0) as u64;

    reported.saturating_sub(streamed_est)
}

fn resolve_generation_ms(
    active: &ActiveTurnState,
    now_ms: u64,
    streamed_burst_ms: u64,
    output_tokens: Option<u64>,
    estimated: bool,
) -> u64 {
    if estimated {
        return streamed_burst_ms;
    }

    let Some(exact_tokens) = output_tokens.filter(|&tokens| tokens > 0) else {
        return streamed_burst_ms;
    };

    let (total_wait_ms, post_ttft_wait_ms) = compute_wait_totals(active, now_ms);

    let model_active_ms = now_ms
        .saturating_sub(active.started_at_ms)
        .saturating_sub(total_wait_ms)
        .max(streamed_burst_ms);

    let post_ttft_model_active_ms = match active.first_output_at_ms {
        Some(first_output) => now_ms
            .saturating_sub(first_output)
            .saturating_sub(post_ttft_wait_ms)
            .max(streamed_burst_ms),
        None => streamed_burst_ms,
    };

    let unstreamed_thought = unstreamed_thought_token_count(active);

    let has_significant_unstreamed_thought =
        unstreamed_thought > 0 && unstreamed_thought.saturating_mul(4) >= exact_tokens;

    let exact_far_exceeds_streamed = exact_tokens as f64
        >= active.estimated_output_tokens.max(1.0) * UNSTREAMED_TOKEN_RATIO_THRESHOLD;

    let post_ttft_basis = if active.had_tool_calls
        || has_significant_unstreamed_thought
        || exact_far_exceeds_streamed
    {
        post_ttft_model_active_ms
    } else {
        streamed_burst_ms
    };

    let post_ttft_rate_unrealistic = exact_far_exceeds_streamed
        && active
            .ttft_ms
            .is_some_and(|ttft| ttft >= MIN_TTFT_MS_FOR_UNSTREAMED_FALLBACK)
        && (post_ttft_basis == 0
            || round_rate(
                exact_tokens,
                post_ttft_basis.max(MIN_GENERATION_MS_FOR_RATE),
            ) > UNSTREAMED_RATE_SANITY_THRESHOLD_TPS);

    if active.first_output_was_tool_call
        || has_significant_unstreamed_thought
        || post_ttft_rate_unrealistic
    {
        return model_active_ms.max(post_ttft_basis);
    }

    post_ttft_basis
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

    let streamed_burst_ms = active
        .accumulated_generation_ms
        .saturating_add(live_burst_ms);

    let (output_tokens, estimated) = resolve_output_tokens(active, streaming);

    let raw_generation_ms =
        resolve_generation_ms(active, now_ms, streamed_burst_ms, output_tokens, estimated);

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
                thought_tokens: None,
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
                thought_tokens: None,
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

        let mut meta = ChatBackendMeta::default();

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
        assert_eq!(codex.thought_tokens, Some(90));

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
        assert_eq!(acp_additive.thought_tokens, Some(30));

        // Antigravity ACP format where outputTokens already includes thoughtTokens.
        let acp_antigravity = extract_acp_prompt_usage_metrics(&json!({
            "inputTokens": 13_969,
            "cachedReadTokens": 11_496,
            "outputTokens": 309,
            "thoughtTokens": 276,
            "totalTokens": 25_774
        }))
        .expect("acp antigravity sample");

        assert_eq!(acp_antigravity.total_input_tokens, Some(25_465));
        assert_eq!(acp_antigravity.cached_read_tokens, Some(11_496));
        assert_eq!(acp_antigravity.output_tokens, Some(309));
        assert_eq!(acp_antigravity.thought_tokens, Some(276));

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
        assert_eq!(acp_inclusive.thought_tokens, None);
    }

    #[test]
    fn unstreamed_thought_tokens_include_pre_ttft_model_time() {
        let mut tracker = SessionMetricsTracker::new(None);

        let _ = tracker.begin_turn(4, 1_000);
        // Silent thinking lasts 9.02s before a single dumped thought chunk and short visible reply.
        let _ = tracker.record_thought_text_chunk("Short thought summary.", 10_020);
        let _ = tracker.record_model_text_chunk("Concise answer to the follow-up.", 10_300);
        let _ = tracker.record_model_text_chunk(" Done.", 10_740);

        let _ = tracker.record_usage_sample(
            &TurnUsageMetricsSample {
                scope: TurnUsageMetricsScope::Turn,
                total_input_tokens: Some(100_000),
                cached_read_tokens: Some(99_500),
                output_tokens: Some(1_411),
                thought_tokens: Some(1_350),
                ..TurnUsageMetricsSample::default()
            },
            10_740,
        );

        let MetricsUpdate::EmitNow(Some(settled)) =
            tracker.settle_turn(TurnOutcome::Completed, 10_740)
        else {
            panic!("expected settled snapshot");
        };

        assert_eq!(settled.ttft_ms, Some(9_020));
        assert_eq!(settled.output_tokens, Some(1_411));
        assert_eq!(settled.generation_ms, Some(9_740));
        assert_eq!(settled.tokens_per_sec, Some(144.9));
        assert!(!settled.tokens_per_sec_estimated);
    }

    #[test]
    fn multi_step_tool_turn_counts_inter_step_model_time_and_excludes_tool_wait() {
        let mut tracker = SessionMetricsTracker::new(None);

        let _ = tracker.begin_turn(6, 0);

        // Step 1: silent thinking and tool call generation for 7.47s, then tool runs for 20s.
        let _ = tracker.record_tool_call_activity(7_470);

        tracker.set_external_wait(false, 27_470);

        // Step 2: model thinks and prepares second tool call for 30s, then tool runs for 20s.
        let _ = tracker.record_tool_call_activity(57_470);

        tracker.set_external_wait(false, 77_470);

        // Step 3: model works for 62.53s, then streams visible final summary over 3.27s.
        let _ = tracker.record_model_text_chunk("Finished all updates across ", 140_000);
        let _ = tracker.record_model_text_chunk("the requested modules.", 143_270);

        let _ = tracker.record_usage_sample(
            &TurnUsageMetricsSample {
                scope: TurnUsageMetricsScope::Turn,
                total_input_tokens: Some(200_000),
                cached_read_tokens: Some(194_000),
                output_tokens: Some(13_825),
                thought_tokens: Some(10_500),
                ..TurnUsageMetricsSample::default()
            },
            143_270,
        );

        let MetricsUpdate::EmitNow(Some(settled)) =
            tracker.settle_turn(TurnOutcome::Completed, 143_270)
        else {
            panic!("expected settled multi-step snapshot");
        };

        // 143,270ms elapsed minus 40,000ms of tool wait = 103,270ms active model time.
        assert_eq!(settled.ttft_ms, Some(7_470));
        assert_eq!(settled.generation_ms, Some(103_270));
        assert_eq!(settled.output_tokens, Some(13_825));
        assert_eq!(settled.tokens_per_sec, Some(133.9));
        assert!(!settled.tokens_per_sec_estimated);
    }

    #[test]
    fn hidden_thinking_without_thought_tokens_field_avoids_inflated_rate() {
        let mut tracker = SessionMetricsTracker::new(None);

        let _ = tracker.begin_turn(3, 0);
        let _ = tracker.record_model_text_chunk("Fixed the bug.", 8_500);
        let _ = tracker.record_model_text_chunk(" All tests pass.", 9_000);

        let _ = tracker.record_usage_sample(
            &TurnUsageMetricsSample {
                scope: TurnUsageMetricsScope::Turn,
                output_tokens: Some(1_200),
                thought_tokens: None,
                ..TurnUsageMetricsSample::default()
            },
            9_000,
        );

        let MetricsUpdate::EmitNow(Some(settled)) =
            tracker.settle_turn(TurnOutcome::Completed, 9_000)
        else {
            panic!("expected settled snapshot");
        };

        assert_eq!(settled.generation_ms, Some(9_000));
        assert_eq!(settled.tokens_per_sec, Some(133.3));
    }

    #[test]
    fn fast_streaming_model_preserves_high_visible_throughput() {
        let mut tracker = SessionMetricsTracker::new(None);

        let _ = tracker.begin_turn(1, 0);

        // Stream ~600 estimated tokens across 0.75s after a 300ms prefill TTFT.
        let chunk = "abcd".repeat(60);

        for idx in 0..10u64 {
            let ts = 300 + idx * 75;
            let _ = tracker.record_model_text_chunk(&chunk, ts);
        }

        let _ = tracker.record_usage_sample(
            &TurnUsageMetricsSample {
                scope: TurnUsageMetricsScope::Turn,
                output_tokens: Some(600),
                thought_tokens: Some(0),
                ..TurnUsageMetricsSample::default()
            },
            1_050,
        );

        let MetricsUpdate::EmitNow(Some(settled)) =
            tracker.settle_turn(TurnOutcome::Completed, 1_050)
        else {
            panic!("expected settled fast streaming snapshot");
        };

        assert_eq!(settled.generation_ms, Some(750));
        assert_eq!(settled.tokens_per_sec, Some(800.0));
    }

    #[test]
    fn streamed_thinking_excludes_initial_prefill_ttft() {
        let mut tracker = SessionMetricsTracker::new(None);

        let _ = tracker.begin_turn(1, 0);

        let thought_chunk = "abcd".repeat(20);

        for idx in 0..10u64 {
            let _ = tracker.record_thought_text_chunk(&thought_chunk, 1_500 + idx * 250);
        }

        let reply_chunk = "abcd".repeat(25);

        let _ = tracker.record_model_text_chunk(&reply_chunk, 4_000);
        let _ = tracker.record_model_text_chunk(&reply_chunk, 4_500);

        let _ = tracker.record_usage_sample(
            &TurnUsageMetricsSample {
                scope: TurnUsageMetricsScope::Turn,
                output_tokens: Some(260),
                thought_tokens: Some(205),
                ..TurnUsageMetricsSample::default()
            },
            4_500,
        );

        let MetricsUpdate::EmitNow(Some(settled)) =
            tracker.settle_turn(TurnOutcome::Completed, 4_500)
        else {
            panic!("expected settled streamed thinking snapshot");
        };

        assert_eq!(settled.generation_ms, Some(3_000));
        assert_eq!(settled.tokens_per_sec, Some(86.7));
    }

    #[test]
    fn tool_input_streaming_resumes_generation_timing_before_execution_wait() {
        let mut tracker = SessionMetricsTracker::new(None);

        let _ = tracker.begin_turn(1, 0);
        // Claude starts tool_use block, streams JSON arguments for 5s, executes tool for 10s,
        // then replies over 1s.
        let _ = tracker.record_tool_call_activity(1_000);

        let json_chunk = "abcd".repeat(50);

        for idx in 0..10u64 {
            let _ = tracker.record_tool_input_chunk(&json_chunk, 1_000 + idx * 500);
        }

        let _ = tracker.record_tool_input_chunk("done", 6_000);

        tracker.set_external_wait(true, 6_000);
        tracker.set_external_wait(false, 16_000);

        let _ = tracker.record_model_text_chunk("Saved file.", 16_000);
        let _ = tracker.record_model_text_chunk(" Ready.", 17_000);

        let _ = tracker.record_usage_sample(
            &TurnUsageMetricsSample {
                scope: TurnUsageMetricsScope::Turn,
                output_tokens: Some(520),
                ..TurnUsageMetricsSample::default()
            },
            17_000,
        );

        let MetricsUpdate::EmitNow(Some(settled)) =
            tracker.settle_turn(TurnOutcome::Completed, 17_000)
        else {
            panic!("expected settled tool input snapshot");
        };

        // 17s total minus 10s tool execution wait = 7s active model time.
        assert_eq!(settled.generation_ms, Some(7_000));
        assert_eq!(settled.tokens_per_sec, Some(74.3));
    }

    #[test]
    fn resumed_session_cumulative_usage_anchors_baseline_without_historical_spike() {
        let mut tracker = SessionMetricsTracker::new(None);

        // Resumed historical turn (turn 5) receives a pre-output stale cumulative sample.
        let _ = tracker.begin_turn(5, 1_000);

        let _ = tracker.record_usage_sample(
            &TurnUsageMetricsSample {
                scope: TurnUsageMetricsScope::Step,
                output_tokens: Some(1_350),
                cumulative_output_tokens: Some(1_350),
                ..TurnUsageMetricsSample::default()
            },
            1_050,
        );

        let _ = tracker.record_model_text_chunk("Follow-up reply", 1_500);

        let _ = tracker.record_usage_sample(
            &TurnUsageMetricsSample {
                scope: TurnUsageMetricsScope::Step,
                output_tokens: Some(61),
                cumulative_output_tokens: Some(1_411),
                ..TurnUsageMetricsSample::default()
            },
            2_500,
        );

        let MetricsUpdate::EmitNow(Some(turn5)) =
            tracker.settle_turn(TurnOutcome::Completed, 2_500)
        else {
            panic!("expected resumed turn 5 metrics");
        };

        assert_eq!(turn5.output_tokens, Some(61));
        assert!(!turn5.tokens_per_sec_estimated);

        // Resumed turn receiving only cumulative total (no step output_tokens) anchors baseline
        // and uses the streaming estimate instead of attributing historical tokens to the turn.
        let mut unkeyed_tracker = SessionMetricsTracker::new(None);

        let _ = unkeyed_tracker.begin_turn(8, 1_000);
        let _ = unkeyed_tracker.record_model_text_chunk("Short resumed reply.", 1_500);

        let _ = unkeyed_tracker.record_usage_sample(
            &TurnUsageMetricsSample {
                scope: TurnUsageMetricsScope::Step,
                output_tokens: None,
                cumulative_output_tokens: Some(4_500),
                ..TurnUsageMetricsSample::default()
            },
            2_500,
        );

        let MetricsUpdate::EmitNow(Some(turn8)) =
            unkeyed_tracker.settle_turn(TurnOutcome::Completed, 2_500)
        else {
            panic!("expected resumed turn 8 metrics");
        };

        assert_eq!(turn8.output_tokens, Some(5));
        assert!(turn8.tokens_per_sec_estimated);

        // Next turn subtracts the anchored 4,500 baseline for exact delta.
        let _ = unkeyed_tracker.begin_turn(9, 5_000);
        let _ = unkeyed_tracker.record_model_text_chunk("Next reply text.", 5_500);

        let _ = unkeyed_tracker.record_usage_sample(
            &TurnUsageMetricsSample {
                scope: TurnUsageMetricsScope::Step,
                output_tokens: None,
                cumulative_output_tokens: Some(4_580),
                ..TurnUsageMetricsSample::default()
            },
            6_500,
        );

        let MetricsUpdate::EmitNow(Some(turn9)) =
            unkeyed_tracker.settle_turn(TurnOutcome::Completed, 6_500)
        else {
            panic!("expected resumed turn 9 metrics");
        };

        assert_eq!(turn9.output_tokens, Some(80));
        assert!(!turn9.tokens_per_sec_estimated);
    }
}
