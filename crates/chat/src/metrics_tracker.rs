//! Per-turn TTFT plus DSH-aligned whole-session prompt-cache hit rate and decode throughput tracking.
//!
//! Aligns cache hit rate and `tok/s` with `deepseek-harness`:
//! - **Whole-session scope**: cache hit rate (`sum(cacheRead) / sum(totalInput)`) and output
//!   speed (`sum(decodeTokens) / (sum(decodeMs) / 1000)`) accumulate across settled steps/turns
//!   for the entire session (or adopt `Scope::Session` host projections such as DSH's
//!   `tokenUsage` and `sessionStats`).
//! - **No streaming estimation**: `tok/s` is computed strictly from provider-reported
//!   `output_tokens` paired with actual decode wall time (`completed_time - first_token_time`),
//!   never from character-count heuristics or pre-TTFT wall time.

use std::collections::HashMap;

use nmd_protocol::chat::{ChatBackendMeta, ChatTurnMetrics, TurnOutcome};

use crate::agent_client::{TurnUsageMetricsSample, TurnUsageMetricsScope};

/// Action returned by `SessionMetricsTracker` to tell `ActiveChat` whether to publish an update.
#[derive(Clone, Debug, PartialEq)]
pub enum MetricsUpdate {
    None,
    EmitNow(Option<ChatTurnMetrics>),
}

/// Parses previously persisted settled metrics from `ChatBackendMeta`.
pub fn parse_cached_turn_metrics(backend_meta: &ChatBackendMeta) -> Option<ChatTurnMetrics> {
    let mut parsed = backend_meta.last_turn_metrics.clone()?;

    parsed.streaming = false;

    if parsed.cache_hit_rate.is_some_and(|rate| !rate.is_finite()) {
        parsed.cache_hit_rate = None;
    }

    if parsed.tokens_per_sec.is_some_and(|tps| !tps.is_finite()) {
        parsed.tokens_per_sec = None;
    }

    // Legacy persisted snapshots could contain character-estimated throughput; drop estimated
    // values so restored sessions only display exact provider-backed decode throughput.
    if parsed.tokens_per_sec_estimated {
        parsed.tokens_per_sec = None;
        parsed.output_tokens = None;
        parsed.generation_ms = None;
        parsed.tokens_per_sec_estimated = false;
    }

    Some(parsed)
}

/// Writes or clears settled metrics in `ChatBackendMeta`.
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
    settled.tokens_per_sec_estimated = false;

    backend_meta.last_turn_metrics = Some(settled);
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct InputCacheTotals {
    total_input_tokens: u64,
    cached_read_tokens: u64,
    cache_write_tokens: u64,
    has_cache_read: bool,
    has_cache_write: bool,
}

impl InputCacheTotals {
    fn from_sample(sample: &TurnUsageMetricsSample) -> Option<Self> {
        let total_input = sample.total_input_tokens?;

        if total_input == 0
            && sample.cached_read_tokens.is_none()
            && sample.cache_write_tokens.is_none()
        {
            return None;
        }

        let cached_read = sample
            .cached_read_tokens
            .map_or(0, |read| read.min(total_input));

        let cache_write = sample.cache_write_tokens.unwrap_or(0);

        Some(Self {
            total_input_tokens: total_input,
            cached_read_tokens: cached_read,
            cache_write_tokens: cache_write,
            has_cache_read: sample.cached_read_tokens.is_some(),
            has_cache_write: sample.cache_write_tokens.is_some(),
        })
    }

    fn is_empty(&self) -> bool {
        self.total_input_tokens == 0 && !self.has_cache_read && !self.has_cache_write
    }

    fn add_assign(&mut self, other: Self) {
        if other.is_empty() {
            return;
        }

        self.total_input_tokens = self
            .total_input_tokens
            .saturating_add(other.total_input_tokens);

        self.cached_read_tokens = self
            .cached_read_tokens
            .saturating_add(other.cached_read_tokens);

        self.cache_write_tokens = self
            .cache_write_tokens
            .saturating_add(other.cache_write_tokens);

        self.has_cache_read |= other.has_cache_read;
        self.has_cache_write |= other.has_cache_write;
    }

    fn merged(mut self, other: Self) -> Self {
        self.add_assign(other);

        self
    }

    fn to_snapshot_fields(self) -> (Option<f64>, Option<u64>, Option<u64>, Option<u64>) {
        if self.total_input_tokens == 0 || !self.has_cache_read {
            return (
                None,
                None,
                self.has_cache_write.then_some(self.cache_write_tokens),
                (self.total_input_tokens > 0).then_some(self.total_input_tokens),
            );
        }

        let clamped_read = self.cached_read_tokens.min(self.total_input_tokens);
        let rate = compute_cache_hit_rate(Some(self.total_input_tokens), Some(clamped_read));

        (
            rate,
            Some(clamped_read),
            self.has_cache_write.then_some(self.cache_write_tokens),
            Some(self.total_input_tokens),
        )
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct DecodeTotals {
    decode_tokens: u64,
    decode_ms: u64,
}

impl DecodeTotals {
    fn is_empty(&self) -> bool {
        self.decode_tokens == 0 && self.decode_ms == 0
    }

    fn add_assign(&mut self, other: Self) {
        self.decode_tokens = self.decode_tokens.saturating_add(other.decode_tokens);
        self.decode_ms = self.decode_ms.saturating_add(other.decode_ms);
    }

    fn merged(mut self, other: Self) -> Self {
        self.add_assign(other);

        self
    }

    fn tokens_per_sec(self) -> Option<f64> {
        if self.decode_tokens == 0 || self.decode_ms == 0 {
            return None;
        }

        let rate = self.decode_tokens as f64 / (self.decode_ms as f64 / 1_000.0);

        (rate.is_finite() && rate > 0.0).then_some(rate)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct KeyedStepDecode {
    first_token_at_ms: u64,
    decode_ms: u64,
    output_tokens: u64,
}

struct ActiveTurnState {
    turn: u32,
    started_at_ms: u64,
    first_output_at_ms: Option<u64>,
    ttft_ms: Option<u64>,
    api_ttft_ms: Option<u64>,
    open_step_first_token_ms: Option<u64>,
    unsettled_step_decode_ms: u64,
    active_step_call_id: Option<String>,
    step_inputs_by_call_id: HashMap<String, InputCacheTotals>,
    unkeyed_step_inputs: InputCacheTotals,
    exact_turn_inputs: Option<InputCacheTotals>,
    step_decodes_by_call_id: HashMap<String, KeyedStepDecode>,
    unkeyed_step_decode: DecodeTotals,
    exact_turn_decode: Option<DecodeTotals>,
    turn_start_cumulative_output_tokens: Option<u64>,
    last_turn_cumulative_output_tokens: Option<u64>,
}

impl ActiveTurnState {
    fn effective_inputs(&self) -> InputCacheTotals {
        if let Some(exact) = self.exact_turn_inputs {
            return exact;
        }

        let mut total = self.unkeyed_step_inputs;

        for bucket in self.step_inputs_by_call_id.values() {
            total.add_assign(*bucket);
        }

        total
    }

    fn step_decode_totals(&self) -> DecodeTotals {
        let mut total = self.unkeyed_step_decode;

        for step in self.step_decodes_by_call_id.values() {
            total.decode_tokens = total.decode_tokens.saturating_add(step.output_tokens);
            total.decode_ms = total.decode_ms.saturating_add(step.decode_ms);
        }

        total
    }

    fn effective_decode(&self) -> DecodeTotals {
        if let Some(exact) = self.exact_turn_decode {
            return exact;
        }

        self.step_decode_totals()
    }
}

/// Tracks per-turn TTFT alongside whole-session prompt-cache hit rate and decode `tok/s`.
pub struct SessionMetricsTracker {
    settled_metrics: Option<ChatTurnMetrics>,
    active_turn: Option<ActiveTurnState>,
    session_inputs: InputCacheTotals,
    session_decode: DecodeTotals,
    projected_session_inputs: Option<InputCacheTotals>,
    projected_session_decode: Option<DecodeTotals>,
    last_known_cumulative_output_tokens: Option<u64>,
}

impl SessionMetricsTracker {
    pub fn new(initial_metrics: Option<ChatTurnMetrics>) -> Self {
        let mut session_inputs = InputCacheTotals::default();
        let mut session_decode = DecodeTotals::default();

        let settled_metrics = initial_metrics.map(|mut metrics| {
            metrics.streaming = false;

            if metrics.tokens_per_sec_estimated {
                metrics.tokens_per_sec = None;
                metrics.output_tokens = None;
                metrics.generation_ms = None;
                metrics.tokens_per_sec_estimated = false;
            }

            if let Some(total_input) = metrics.total_input_tokens
                && total_input > 0
                && let Some(cached_read) = metrics.cached_read_tokens
            {
                session_inputs = InputCacheTotals {
                    total_input_tokens: total_input,
                    cached_read_tokens: cached_read.min(total_input),
                    cache_write_tokens: metrics.cache_write_tokens.unwrap_or(0),
                    has_cache_read: true,
                    has_cache_write: metrics.cache_write_tokens.is_some(),
                };
            }

            if let (Some(output), Some(gen_ms)) = (metrics.output_tokens, metrics.generation_ms)
                && output > 0
                && gen_ms > 0
            {
                session_decode = DecodeTotals {
                    decode_tokens: output,
                    decode_ms: gen_ms,
                };
            }

            metrics
        });

        Self {
            settled_metrics,
            active_turn: None,
            session_inputs,
            session_decode,
            projected_session_inputs: None,
            projected_session_decode: None,
            last_known_cumulative_output_tokens: None,
        }
    }

    pub fn last_settled_metrics(&self) -> Option<&ChatTurnMetrics> {
        self.settled_metrics.as_ref()
    }

    pub fn clear_settled_metrics(&mut self) -> MetricsUpdate {
        if self.active_turn.is_some()
            || (self.settled_metrics.is_none()
                && self.session_inputs.is_empty()
                && self.session_decode.is_empty()
                && self.projected_session_inputs.is_none()
                && self.projected_session_decode.is_none())
        {
            return MetricsUpdate::None;
        }

        self.settled_metrics = None;
        self.session_inputs = InputCacheTotals::default();
        self.session_decode = DecodeTotals::default();
        self.projected_session_inputs = None;
        self.projected_session_decode = None;
        self.last_known_cumulative_output_tokens = None;

        MetricsUpdate::EmitNow(None)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn snapshot(&self, now_ms: u64) -> Option<ChatTurnMetrics> {
        if let Some(active) = self.active_turn.as_ref() {
            Some(self.build_active_snapshot(active, true, now_ms))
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
            open_step_first_token_ms: None,
            unsettled_step_decode_ms: 0,
            active_step_call_id: None,
            step_inputs_by_call_id: HashMap::new(),
            unkeyed_step_inputs: InputCacheTotals::default(),
            exact_turn_inputs: None,
            step_decodes_by_call_id: HashMap::new(),
            unkeyed_step_decode: DecodeTotals::default(),
            exact_turn_decode: None,
            turn_start_cumulative_output_tokens: self.last_known_cumulative_output_tokens,
            last_turn_cumulative_output_tokens: self.last_known_cumulative_output_tokens,
        };

        let snapshot = self.build_active_snapshot(&active, true, started_at_ms);

        self.active_turn = Some(active);

        MetricsUpdate::EmitNow(Some(snapshot))
    }

    pub fn record_model_text_chunk(&mut self, text: &str, timestamp_ms: u64) -> MetricsUpdate {
        self.record_token_delta(text, timestamp_ms)
    }

    pub fn record_thought_text_chunk(&mut self, text: &str, timestamp_ms: u64) -> MetricsUpdate {
        self.record_token_delta(text, timestamp_ms)
    }

    pub fn record_tool_input_chunk(&mut self, text: &str, timestamp_ms: u64) -> MetricsUpdate {
        self.record_token_delta(text, timestamp_ms)
    }

    fn record_token_delta(&mut self, text: &str, timestamp_ms: u64) -> MetricsUpdate {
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

        if active.open_step_first_token_ms.is_none() {
            active.open_step_first_token_ms = Some(timestamp_ms);
        }

        if emit_immediately {
            let active_ref = self.active_turn.as_ref().expect("active turn");
            let snapshot = self.build_active_snapshot(active_ref, true, timestamp_ms);

            return MetricsUpdate::EmitNow(Some(snapshot));
        }

        MetricsUpdate::None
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

        if active.open_step_first_token_ms.is_none() {
            active.open_step_first_token_ms = Some(timestamp_ms);
        }

        // For non-keyed steps (e.g. ACP / Codex / unkeyed tool handoff), close the current step's
        // decode interval before external tool execution begins so tool wait time is excluded.
        // Keyed steps (Claude `message_start` -> `content_block_start(tool_use)` -> `ToolInputDelta`
        // -> `assistant`) keep their step start open until the keyed `assistant` usage arrives.
        if active.active_step_call_id.is_none()
            && let Some(first_ms) = active.open_step_first_token_ms.take()
        {
            active.unsettled_step_decode_ms = active
                .unsettled_step_decode_ms
                .saturating_add(timestamp_ms.saturating_sub(first_ms));
        }

        if emit_immediately {
            let active_ref = self.active_turn.as_ref().expect("active turn");
            let snapshot = self.build_active_snapshot(active_ref, true, timestamp_ms);

            MetricsUpdate::EmitNow(Some(snapshot))
        } else {
            MetricsUpdate::None
        }
    }

    pub fn set_external_wait(&mut self, waiting: bool, timestamp_ms: u64) {
        if !waiting {
            return;
        }

        self.pause_generation(timestamp_ms);
    }

    pub fn pause_generation(&mut self, timestamp_ms: u64) {
        let Some(active) = self.active_turn.as_mut() else {
            return;
        };

        if active.active_step_call_id.is_none()
            && let Some(first_ms) = active.open_step_first_token_ms.take()
        {
            active.unsettled_step_decode_ms = active
                .unsettled_step_decode_ms
                .saturating_add(timestamp_ms.saturating_sub(first_ms));
        }
    }

    pub fn record_usage_sample(
        &mut self,
        sample: &TurnUsageMetricsSample,
        timestamp_ms: u64,
    ) -> MetricsUpdate {
        if sample.scope == TurnUsageMetricsScope::Session {
            return self.apply_session_projection_sample(sample, timestamp_ms);
        }

        let Some(active) = self.active_turn.as_mut() else {
            if let Some(cumulative) = sample.cumulative_output_tokens {
                self.last_known_cumulative_output_tokens = Some(cumulative);
            }

            return MetricsUpdate::None;
        };

        if let Some(api_ttft_ms) = sample.api_ttft_ms {
            active.api_ttft_ms = Some(api_ttft_ms);
        }

        if sample.scope == TurnUsageMetricsScope::Step {
            // Codex resumed sessions can emit a stale pre-output `thread/tokenUsage/updated`
            // snapshot before any token arrives in the new turn; anchor the baseline without
            // attributing historical usage as a new step.
            if let Some(cumulative) = sample.cumulative_output_tokens
                && active.turn > 1
                && active.first_output_at_ms.is_none()
                && active.turn_start_cumulative_output_tokens.is_none()
            {
                active.turn_start_cumulative_output_tokens = Some(cumulative);
                active.last_turn_cumulative_output_tokens = Some(cumulative);
                self.last_known_cumulative_output_tokens = Some(cumulative);

                return MetricsUpdate::None;
            }

            if let Some(cumulative) = sample.cumulative_output_tokens
                && active.last_turn_cumulative_output_tokens == Some(cumulative)
                && active.open_step_first_token_ms.is_none()
                && active.unsettled_step_decode_ms == 0
                && sample.decode_ms.is_none()
            {
                return MetricsUpdate::None;
            }

            apply_step_input_sample(active, sample);

            let next_cumulative = apply_step_decode_sample(active, sample, timestamp_ms);

            if let Some(cumulative) = next_cumulative {
                self.last_known_cumulative_output_tokens = Some(cumulative);
            }
        } else {
            apply_turn_input_sample(active, sample);
            apply_turn_decode_sample(active, sample, timestamp_ms);
        }

        let active_ref = self.active_turn.as_ref().expect("active turn");
        let snapshot = self.build_active_snapshot(active_ref, true, timestamp_ms);

        MetricsUpdate::EmitNow(Some(snapshot))
    }

    pub fn settle_turn(&mut self, outcome: TurnOutcome, timestamp_ms: u64) -> MetricsUpdate {
        let Some(active) = self.active_turn.take() else {
            return MetricsUpdate::None;
        };

        let turn_inputs = active.effective_inputs();
        let turn_decode = active.effective_decode();

        let had_signal = active.first_output_at_ms.is_some()
            || !turn_inputs.is_empty()
            || !turn_decode.is_empty();

        // If cancelled or errored before receiving any model signal, restore the last settled
        // snapshot without polluting session totals.
        if outcome != TurnOutcome::Completed && !had_signal {
            return MetricsUpdate::EmitNow(self.settled_metrics.clone());
        }

        self.session_inputs.add_assign(turn_inputs);
        self.session_decode.add_assign(turn_decode);

        let final_snapshot = self.build_settled_snapshot(
            active.turn,
            active.ttft_ms,
            active.api_ttft_ms,
            timestamp_ms,
        );

        self.settled_metrics = Some(final_snapshot.clone());

        MetricsUpdate::EmitNow(Some(final_snapshot))
    }

    fn apply_session_projection_sample(
        &mut self,
        sample: &TurnUsageMetricsSample,
        timestamp_ms: u64,
    ) -> MetricsUpdate {
        let mut changed = false;

        if let Some(inputs) = InputCacheTotals::from_sample(sample) {
            if self.projected_session_inputs != Some(inputs) {
                self.projected_session_inputs = Some(inputs);
                changed = true;
            }
        } else if sample.total_input_tokens == Some(0) {
            let empty = InputCacheTotals::default();

            if self.projected_session_inputs != Some(empty) {
                self.projected_session_inputs = Some(empty);
                changed = true;
            }
        }

        if let (Some(decode_tokens), Some(decode_ms)) = (sample.output_tokens, sample.decode_ms) {
            let decode = DecodeTotals {
                decode_tokens,
                decode_ms,
            };

            if self.projected_session_decode != Some(decode) {
                self.projected_session_decode = Some(decode);
                changed = true;
            }
        }

        if !changed {
            return MetricsUpdate::None;
        }

        if let Some(active) = self.active_turn.as_ref() {
            let snapshot = self.build_active_snapshot(active, true, timestamp_ms);

            return MetricsUpdate::EmitNow(Some(snapshot));
        }

        let (turn, ttft_ms, api_ttft_ms) = self
            .settled_metrics
            .as_ref()
            .map_or((0, None, None), |m| (m.turn, m.ttft_ms, m.api_ttft_ms));

        let next = self.build_settled_snapshot(turn, ttft_ms, api_ttft_ms, timestamp_ms);

        if next.cache_hit_rate.is_none()
            && next.tokens_per_sec.is_none()
            && next.ttft_ms.is_none()
            && self.settled_metrics.is_none()
        {
            return MetricsUpdate::None;
        }

        self.settled_metrics = Some(next.clone());

        MetricsUpdate::EmitNow(Some(next))
    }

    fn effective_session_inputs(&self, active: Option<&ActiveTurnState>) -> InputCacheTotals {
        if let Some(projected) = self.projected_session_inputs {
            return projected;
        }

        match active {
            Some(turn) => self.session_inputs.merged(turn.effective_inputs()),
            None => self.session_inputs,
        }
    }

    fn effective_session_decode(&self, active: Option<&ActiveTurnState>) -> DecodeTotals {
        if let Some(projected) = self.projected_session_decode {
            return projected;
        }

        match active {
            Some(turn) => self.session_decode.merged(turn.effective_decode()),
            None => self.session_decode,
        }
    }

    fn build_active_snapshot(
        &self,
        active: &ActiveTurnState,
        streaming: bool,
        now_ms: u64,
    ) -> ChatTurnMetrics {
        let inputs = self.effective_session_inputs(Some(active));
        let decode = self.effective_session_decode(Some(active));

        build_metrics_snapshot(
            active.turn,
            active.ttft_ms,
            active.api_ttft_ms,
            inputs,
            decode,
            streaming,
            now_ms,
        )
    }

    fn build_settled_snapshot(
        &self,
        turn: u32,
        ttft_ms: Option<u64>,
        api_ttft_ms: Option<u64>,
        now_ms: u64,
    ) -> ChatTurnMetrics {
        let inputs = self.effective_session_inputs(None);
        let decode = self.effective_session_decode(None);

        build_metrics_snapshot(turn, ttft_ms, api_ttft_ms, inputs, decode, false, now_ms)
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

fn apply_step_input_sample(active: &mut ActiveTurnState, sample: &TurnUsageMetricsSample) {
    let Some(bucket) = InputCacheTotals::from_sample(sample) else {
        return;
    };

    if let Some(call_id) = sample.call_id.as_deref().filter(|id| !id.is_empty()) {
        active
            .step_inputs_by_call_id
            .insert(call_id.to_string(), bucket);
    } else {
        active.unkeyed_step_inputs.add_assign(bucket);
    }
}

fn apply_turn_input_sample(active: &mut ActiveTurnState, sample: &TurnUsageMetricsSample) {
    if let Some(bucket) = InputCacheTotals::from_sample(sample) {
        active.exact_turn_inputs = Some(bucket);
    }
}

fn resolve_step_output_tokens(
    active: &mut ActiveTurnState,
    sample: &TurnUsageMetricsSample,
) -> (Option<u64>, Option<u64>) {
    if let Some(cumulative) = sample.cumulative_output_tokens {
        if active.turn_start_cumulative_output_tokens.is_none() {
            if active.turn > 1 && sample.output_tokens.is_none() {
                active.turn_start_cumulative_output_tokens = Some(cumulative);
                active.last_turn_cumulative_output_tokens = Some(cumulative);

                return (None, Some(cumulative));
            }

            let baseline = sample
                .output_tokens
                .map_or(0, |output| cumulative.saturating_sub(output));

            active.turn_start_cumulative_output_tokens = Some(baseline);
            active.last_turn_cumulative_output_tokens = Some(baseline);
        }

        let prev = active
            .last_turn_cumulative_output_tokens
            .or(active.turn_start_cumulative_output_tokens)
            .unwrap_or(0);

        active.last_turn_cumulative_output_tokens = Some(cumulative);

        let delta = cumulative.saturating_sub(prev);
        let step_output = (delta > 0).then_some(delta).or(sample.output_tokens);

        return (step_output, Some(cumulative));
    }

    (sample.output_tokens, None)
}

fn apply_step_decode_sample(
    active: &mut ActiveTurnState,
    sample: &TurnUsageMetricsSample,
    timestamp_ms: u64,
) -> Option<u64> {
    let (step_output_tokens, next_cumulative) = resolve_step_output_tokens(active, sample);

    if let Some(call_id) = sample.call_id.as_deref().filter(|id| !id.is_empty()) {
        if let Some(existing) = active.step_decodes_by_call_id.get_mut(call_id) {
            if let Some(out) = step_output_tokens {
                existing.decode_ms = sample
                    .decode_ms
                    .unwrap_or_else(|| timestamp_ms.saturating_sub(existing.first_token_at_ms));

                existing.output_tokens = out;
            }

            return next_cumulative;
        }

        if let Some(explicit_ms) = sample.decode_ms {
            if let Some(out) = step_output_tokens {
                active.open_step_first_token_ms = None;
                active.unsettled_step_decode_ms = 0;
                active.active_step_call_id = None;

                active.step_decodes_by_call_id.insert(
                    call_id.to_string(),
                    KeyedStepDecode {
                        first_token_at_ms: timestamp_ms.saturating_sub(explicit_ms),
                        decode_ms: explicit_ms,
                        output_tokens: out,
                    },
                );
            }

            return next_cumulative;
        }

        if let Some(first_ms) = active.open_step_first_token_ms {
            if let Some(out) = step_output_tokens {
                active.open_step_first_token_ms = None;

                let decode_ms = active
                    .unsettled_step_decode_ms
                    .saturating_add(timestamp_ms.saturating_sub(first_ms));

                active.unsettled_step_decode_ms = 0;
                active.active_step_call_id = None;

                active.step_decodes_by_call_id.insert(
                    call_id.to_string(),
                    KeyedStepDecode {
                        first_token_at_ms: first_ms,
                        decode_ms,
                        output_tokens: out,
                    },
                );
            }

            return next_cumulative;
        }

        if active.unsettled_step_decode_ms > 0 {
            if let Some(out) = step_output_tokens {
                let decode_ms = active.unsettled_step_decode_ms;

                active.unsettled_step_decode_ms = 0;
                active.active_step_call_id = None;

                active.step_decodes_by_call_id.insert(
                    call_id.to_string(),
                    KeyedStepDecode {
                        first_token_at_ms: timestamp_ms.saturating_sub(decode_ms),
                        decode_ms,
                        output_tokens: out,
                    },
                );
            }

            return next_cumulative;
        }

        // Pre-token step open (e.g. Claude `message_start` before any content delta): remember the
        // active `call_id` so subsequent `ToolCallStarted` / `ToolInputDelta` keep the step open
        // until the step's final `assistant` usage arrives.
        active.active_step_call_id = Some(call_id.to_string());

        return next_cumulative;
    }

    // Unkeyed step settlement (e.g. DSH `assistant/message` fallback or Codex `thread/tokenUsage/updated`).
    active.active_step_call_id = None;

    let step_ms = if let Some(explicit_ms) = sample.decode_ms {
        active.open_step_first_token_ms = None;
        active.unsettled_step_decode_ms = 0;

        Some(explicit_ms)
    } else if let Some(first_ms) = active.open_step_first_token_ms.take() {
        let ms = active
            .unsettled_step_decode_ms
            .saturating_add(timestamp_ms.saturating_sub(first_ms));

        active.unsettled_step_decode_ms = 0;

        Some(ms)
    } else if active.unsettled_step_decode_ms > 0 {
        let ms = active.unsettled_step_decode_ms;

        active.unsettled_step_decode_ms = 0;

        Some(ms)
    } else {
        None
    };

    if let (Some(out), Some(ms)) = (step_output_tokens, step_ms) {
        active.unkeyed_step_decode.decode_tokens =
            active.unkeyed_step_decode.decode_tokens.saturating_add(out);

        active.unkeyed_step_decode.decode_ms =
            active.unkeyed_step_decode.decode_ms.saturating_add(ms);
    }

    next_cumulative
}

fn apply_turn_decode_sample(
    active: &mut ActiveTurnState,
    sample: &TurnUsageMetricsSample,
    timestamp_ms: u64,
) {
    if let Some(first_ms) = active.open_step_first_token_ms.take() {
        active.unsettled_step_decode_ms = active
            .unsettled_step_decode_ms
            .saturating_add(timestamp_ms.saturating_sub(first_ms));
    }

    active.active_step_call_id = None;

    let Some(output_tokens) = sample.output_tokens else {
        return;
    };

    let step_totals = active.step_decode_totals();

    let total_decode_ms = sample.decode_ms.unwrap_or_else(|| {
        step_totals
            .decode_ms
            .saturating_add(active.unsettled_step_decode_ms)
    });

    if total_decode_ms > 0 || !step_totals.is_empty() {
        active.exact_turn_decode = Some(DecodeTotals {
            decode_tokens: output_tokens,
            decode_ms: total_decode_ms,
        });
    }
}

fn build_metrics_snapshot(
    turn: u32,
    ttft_ms: Option<u64>,
    api_ttft_ms: Option<u64>,
    inputs: InputCacheTotals,
    decode: DecodeTotals,
    streaming: bool,
    now_ms: u64,
) -> ChatTurnMetrics {
    let (cache_hit_rate, cached_read_tokens, cache_write_tokens, total_input_tokens) =
        inputs.to_snapshot_fields();

    let tokens_per_sec = decode.tokens_per_sec();

    ChatTurnMetrics {
        turn,
        ttft_ms,
        api_ttft_ms,
        cache_hit_rate,
        cached_read_tokens,
        cache_write_tokens,
        total_input_tokens,
        output_tokens: (decode.decode_tokens > 0 && decode.decode_ms > 0)
            .then_some(decode.decode_tokens),
        generation_ms: (decode.decode_tokens > 0 && decode.decode_ms > 0)
            .then_some(decode.decode_ms),
        tokens_per_sec,
        tokens_per_sec_estimated: false,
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
    use crate::dsh::normalize::{
        extract_dsh_assistant_event_usage_metrics, extract_dsh_assistant_usage_metrics,
        normalize_dsh_session_stats_projection, normalize_dsh_token_usage_projection,
    };

    #[test]
    fn tracker_omits_streaming_estimates_excludes_tool_wait_and_uses_step_decode_time() {
        let mut tracker = SessionMetricsTracker::new(None);

        let started = tracker.begin_turn(1, 1_000);

        let MetricsUpdate::EmitNow(Some(start_snap)) = started else {
            panic!("expected immediate start snapshot");
        };

        assert!(start_snap.streaming);
        assert_eq!(start_snap.ttft_ms, None);
        assert_eq!(start_snap.tokens_per_sec, None);

        // First text chunk arrives at +500ms -> immediate TTFT emission, no estimated tok/s.
        let first = tracker.record_model_text_chunk("Hello world!!", 1_500);

        let MetricsUpdate::EmitNow(Some(first_snap)) = first else {
            panic!("expected immediate first-token snapshot");
        };

        assert_eq!(first_snap.ttft_ms, Some(500));
        assert!(first_snap.streaming);
        assert_eq!(first_snap.tokens_per_sec, None);
        assert!(!first_snap.tokens_per_sec_estimated);

        // Subsequent streaming chunks do not emit estimated rates or trigger redraws.
        assert_eq!(
            tracker.record_model_text_chunk(" more streaming text here", 2_000),
            MetricsUpdate::None
        );

        // Tool call starts at 2_500ms and runs for 20 seconds -> step decode closes at 2_500ms.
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
                decode_ms: None,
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
        assert_eq!(usage_snap.generation_ms, Some(1_000));
        assert_eq!(usage_snap.output_tokens, Some(50));
        assert_eq!(usage_snap.tokens_per_sec, Some(50.0));
        assert!(!usage_snap.tokens_per_sec_estimated);

        // Second generation step lasts 1_000ms (22_500 -> 23_500).
        assert_eq!(
            tracker.record_model_text_chunk("Final answer", 22_500),
            MetricsUpdate::None
        );
        assert_eq!(
            tracker.record_model_text_chunk(" complete.", 23_500),
            MetricsUpdate::None
        );

        let _ = tracker.record_usage_sample(
            &TurnUsageMetricsSample {
                scope: TurnUsageMetricsScope::Turn,
                call_id: None,
                total_input_tokens: Some(2_000),
                cached_read_tokens: Some(1_700),
                cache_write_tokens: Some(100),
                output_tokens: Some(100),
                decode_ms: None,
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

        // Total decode = 1_000ms (1_500..2_500) + 1_000ms (22_500..23_500) = 2_000ms.
        assert!(!final_snap.streaming);
        assert_eq!(final_snap.generation_ms, Some(2_000));
        assert_eq!(final_snap.output_tokens, Some(100));
        assert_eq!(final_snap.tokens_per_sec, Some(50.0));
        assert!(!final_snap.tokens_per_sec_estimated);
        assert_eq!(final_snap.total_input_tokens, Some(2_000));
        assert_eq!(final_snap.cached_read_tokens, Some(1_700));
        assert_eq!(final_snap.cache_hit_rate, Some(0.85));
    }

    #[test]
    fn session_accumulates_cache_hit_rate_and_decode_throughput_across_steps_and_turns() {
        let mut tracker = SessionMetricsTracker::new(None);

        // Turn 1: Step 1 (1_000 input / 500 cached, 60 tok in 2_000ms) + Step 2 (2_000 input / 1_900 cached, 40 tok in 1_000ms).
        let _ = tracker.begin_turn(1, 0);
        let _ = tracker.record_model_text_chunk("Step 1", 500);

        let _ = tracker.record_usage_sample(
            &TurnUsageMetricsSample {
                scope: TurnUsageMetricsScope::Step,
                total_input_tokens: Some(1_000),
                cached_read_tokens: Some(500),
                cache_write_tokens: Some(200),
                output_tokens: Some(60),
                ..TurnUsageMetricsSample::default()
            },
            2_500,
        );

        // Tool runs 2_500..5_000, Step 2 starts streaming at 5_500 (500ms prefill TTFT excluded).
        let _ = tracker.record_model_text_chunk("Step 2", 5_500);

        let _ = tracker.record_usage_sample(
            &TurnUsageMetricsSample {
                scope: TurnUsageMetricsScope::Step,
                total_input_tokens: Some(2_000),
                cached_read_tokens: Some(1_900),
                cache_write_tokens: Some(50),
                output_tokens: Some(40),
                ..TurnUsageMetricsSample::default()
            },
            6_500,
        );

        let MetricsUpdate::EmitNow(Some(turn1)) =
            tracker.settle_turn(TurnOutcome::Completed, 6_500)
        else {
            panic!("expected turn 1 metrics");
        };

        // Turn 1 weighted cache hit = (500 + 1_900) / (1_000 + 2_000) = 2_400 / 3_000 = 0.80.
        assert_eq!(turn1.total_input_tokens, Some(3_000));
        assert_eq!(turn1.cached_read_tokens, Some(2_400));
        assert_eq!(turn1.cache_write_tokens, Some(250));
        assert_eq!(turn1.cache_hit_rate, Some(0.8));
        // Turn 1 decode = (60 + 40) tok / (2_000 + 1_000)ms = 100 / 3.0.
        assert_eq!(turn1.output_tokens, Some(100));
        assert_eq!(turn1.generation_ms, Some(3_000));
        assert!((turn1.tokens_per_sec.unwrap() - (100.0 / 3.0)).abs() < 1e-9);

        // Turn 2 starts: TTFT resets to None, while session cumulative cache & tok/s remain visible.
        let MetricsUpdate::EmitNow(Some(turn2_start)) = tracker.begin_turn(2, 10_000) else {
            panic!("expected turn 2 start snapshot");
        };

        assert_eq!(turn2_start.ttft_ms, None);
        assert_eq!(turn2_start.cache_hit_rate, Some(0.8));
        assert_eq!(turn2_start.output_tokens, Some(100));
        assert_eq!(turn2_start.generation_ms, Some(3_000));

        // Turn 2: 3_000 input / 3_000 cached, 200 tok in 2_000ms.
        let _ = tracker.record_model_text_chunk("Turn 2", 10_400);

        let _ = tracker.record_usage_sample(
            &TurnUsageMetricsSample {
                scope: TurnUsageMetricsScope::Step,
                total_input_tokens: Some(3_000),
                cached_read_tokens: Some(3_000),
                cache_write_tokens: Some(0),
                output_tokens: Some(200),
                ..TurnUsageMetricsSample::default()
            },
            12_400,
        );

        let MetricsUpdate::EmitNow(Some(turn2)) =
            tracker.settle_turn(TurnOutcome::Completed, 12_400)
        else {
            panic!("expected turn 2 settled metrics");
        };

        // Session cumulative cache hit = 5_400 / 6_000 = 0.90.
        assert_eq!(turn2.ttft_ms, Some(400));
        assert_eq!(turn2.total_input_tokens, Some(6_000));
        assert_eq!(turn2.cached_read_tokens, Some(5_400));
        assert_eq!(turn2.cache_hit_rate, Some(0.9));
        // Session cumulative decode = 300 tok / 5_000ms = 60.0 tok/s.
        assert_eq!(turn2.output_tokens, Some(300));
        assert_eq!(turn2.generation_ms, Some(5_000));
        assert_eq!(turn2.tokens_per_sec, Some(60.0));

        // Persisting and rehydrating continues accumulating seamlessly.
        let mut meta = ChatBackendMeta::default();

        write_cached_turn_metrics(&mut meta, tracker.last_settled_metrics());

        let restored = parse_cached_turn_metrics(&meta).expect("persisted metrics");

        let mut resumed = SessionMetricsTracker::new(Some(restored));

        let _ = resumed.begin_turn(3, 20_000);
        let _ = resumed.record_model_text_chunk("Turn 3", 20_200);

        let _ = resumed.record_usage_sample(
            &TurnUsageMetricsSample {
                scope: TurnUsageMetricsScope::Step,
                total_input_tokens: Some(4_000),
                cached_read_tokens: Some(3_600),
                output_tokens: Some(100),
                ..TurnUsageMetricsSample::default()
            },
            25_200,
        );

        let MetricsUpdate::EmitNow(Some(turn3)) =
            resumed.settle_turn(TurnOutcome::Completed, 25_200)
        else {
            panic!("expected turn 3 metrics");
        };

        // 9_000 / 10_000 = 0.90; 400 tok / 10_000ms = 40.0 tok/s.
        assert_eq!(turn3.total_input_tokens, Some(10_000));
        assert_eq!(turn3.cached_read_tokens, Some(9_000));
        assert_eq!(turn3.cache_hit_rate, Some(0.9));
        assert_eq!(turn3.output_tokens, Some(400));
        assert_eq!(turn3.generation_ms, Some(10_000));
        assert_eq!(turn3.tokens_per_sec, Some(40.0));
    }

    #[test]
    fn dsh_session_projections_supply_cache_and_decode_totals() {
        let mut tracker = SessionMetricsTracker::new(None);

        let usage_sample = normalize_dsh_token_usage_projection(&json!({
            "uncachedInputTokens": 1_000,
            "outputTokens": 500,
            "cacheReadTokens": 8_500,
            "cacheWriteTokens": 500
        }))
        .expect("tokenUsage projection");

        let stats_sample = normalize_dsh_session_stats_projection(&json!({
            "turns": 2,
            "steps": 3,
            "llmMs": 6_000,
            "toolMs": 1_200,
            "ttftMs": 900,
            "ttftSteps": 3,
            "decodeMs": 5_000,
            "decodeTokens": 250
        }))
        .expect("sessionStats projection");

        let MetricsUpdate::EmitNow(Some(after_usage)) =
            tracker.record_usage_sample(&usage_sample, 1_000)
        else {
            panic!("expected idle session projection emit");
        };

        assert_eq!(after_usage.total_input_tokens, Some(10_000));
        assert_eq!(after_usage.cached_read_tokens, Some(8_500));
        assert_eq!(after_usage.cache_write_tokens, Some(500));
        assert_eq!(after_usage.cache_hit_rate, Some(0.85));
        assert_eq!(after_usage.tokens_per_sec, None);

        let MetricsUpdate::EmitNow(Some(after_stats)) =
            tracker.record_usage_sample(&stats_sample, 1_001)
        else {
            panic!("expected sessionStats projection emit");
        };

        assert_eq!(after_stats.output_tokens, Some(250));
        assert_eq!(after_stats.generation_ms, Some(5_000));
        assert_eq!(after_stats.tokens_per_sec, Some(50.0));
        assert!(!after_stats.tokens_per_sec_estimated);

        // Identical projection emits nothing (avoids unnecessary GPUI redraws).
        assert_eq!(
            tracker.record_usage_sample(&stats_sample, 1_002),
            MetricsUpdate::None
        );
    }

    #[test]
    fn error_turn_without_signal_restores_previous_settled_metrics_and_roundtrips_meta() {
        let mut tracker = SessionMetricsTracker::new(None);

        let _ = tracker.begin_turn(1, 100);
        let _ = tracker.record_model_text_chunk("Hello world", 300);

        let _ = tracker.record_usage_sample(
            &TurnUsageMetricsSample {
                scope: TurnUsageMetricsScope::Step,
                total_input_tokens: Some(1_000),
                cached_read_tokens: Some(750),
                output_tokens: Some(50),
                ..TurnUsageMetricsSample::default()
            },
            1_300,
        );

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
    fn claude_keyed_steps_do_not_double_count_message_start_and_tool_input_streaming() {
        let mut tracker = SessionMetricsTracker::new(None);

        let _ = tracker.begin_turn(1, 0);

        // message_start arrives BEFORE any token delta: records inputs, does not close decode.
        let _ = tracker.record_usage_sample(
            &TurnUsageMetricsSample {
                scope: TurnUsageMetricsScope::Step,
                call_id: Some("msg_1".to_string()),
                total_input_tokens: Some(1_000),
                cached_read_tokens: Some(800),
                cache_write_tokens: Some(100),
                output_tokens: Some(1),
                ..TurnUsageMetricsSample::default()
            },
            400,
        );

        // content_block_start(tool_use) + input_json_delta stream from 1_000..6_000.
        let _ = tracker.record_tool_call_activity(1_000);
        let _ = tracker.record_tool_input_chunk("{\"path\":\"a.rs\"}", 3_000);
        let _ = tracker.record_tool_input_chunk("}", 6_000);

        // assistant message for msg_1 settles step 1 (decode_ms = 6_000 - 1_000 = 5_000ms).
        let _ = tracker.record_usage_sample(
            &TurnUsageMetricsSample {
                scope: TurnUsageMetricsScope::Step,
                call_id: Some("msg_1".to_string()),
                total_input_tokens: Some(1_000),
                cached_read_tokens: Some(800),
                cache_write_tokens: Some(100),
                output_tokens: Some(250),
                ..TurnUsageMetricsSample::default()
            },
            6_000,
        );

        // Tool runs 6_000..16_000.
        tracker.set_external_wait(true, 6_000);
        tracker.set_external_wait(false, 16_000);

        // Step 2: message_start -> text streams 16_500..17_500 -> assistant(msg_2) -> result(Turn).
        let _ = tracker.record_usage_sample(
            &TurnUsageMetricsSample {
                scope: TurnUsageMetricsScope::Step,
                call_id: Some("msg_2".to_string()),
                total_input_tokens: Some(2_000),
                cached_read_tokens: Some(1_900),
                cache_write_tokens: Some(0),
                output_tokens: Some(1),
                ..TurnUsageMetricsSample::default()
            },
            16_200,
        );

        let _ = tracker.record_model_text_chunk("Saved.", 16_500);

        let _ = tracker.record_usage_sample(
            &TurnUsageMetricsSample {
                scope: TurnUsageMetricsScope::Step,
                call_id: Some("msg_2".to_string()),
                total_input_tokens: Some(2_000),
                cached_read_tokens: Some(1_900),
                cache_write_tokens: Some(0),
                output_tokens: Some(50),
                ..TurnUsageMetricsSample::default()
            },
            17_500,
        );

        let _ = tracker.record_usage_sample(
            &TurnUsageMetricsSample {
                scope: TurnUsageMetricsScope::Turn,
                total_input_tokens: Some(3_000),
                cached_read_tokens: Some(2_700),
                cache_write_tokens: Some(100),
                output_tokens: Some(300),
                ..TurnUsageMetricsSample::default()
            },
            17_500,
        );

        let MetricsUpdate::EmitNow(Some(settled)) =
            tracker.settle_turn(TurnOutcome::Completed, 17_500)
        else {
            panic!("expected settled snapshot");
        };

        assert_eq!(settled.total_input_tokens, Some(3_000));
        assert_eq!(settled.cached_read_tokens, Some(2_700));
        assert_eq!(settled.cache_hit_rate, Some(0.9));
        // Step 1 decode = 5_000ms + Step 2 decode = 1_000ms = 6_000ms; 300 tok / 6s = 50 tok/s.
        assert_eq!(settled.generation_ms, Some(6_000));
        assert_eq!(settled.output_tokens, Some(300));
        assert_eq!(settled.tokens_per_sec, Some(50.0));
    }

    #[test]
    fn cumulative_output_tokens_accumulate_across_session_with_exact_deltas() {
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

        // Session cumulative: 40 + 25 = 65 tokens across 1_000 + 1_000 = 2_000ms.
        assert_eq!(turn2.output_tokens, Some(65));
        assert_eq!(turn2.generation_ms, Some(2_000));
        assert_eq!(turn2.tokens_per_sec, Some(32.5));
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

        let dsh_event = json!({
            "type": "assistant/message",
            "time": 2_400,
            "data": {
                "usage": {
                    "inputTokens": 200,
                    "cacheReadTokens": 800,
                    "outputTokens": 70
                },
                "stream": [
                    { "type": "chunk", "time": 1_000, "chunk": { "type": "block-start", "blockType": "text" } },
                    { "type": "text-chunks", "time0": 1_100, "dt": [300], "texts": ["", "Hello"] }
                ]
            }
        });

        let dsh_event_sample =
            extract_dsh_assistant_event_usage_metrics(dsh_event.as_object().unwrap())
                .expect("dsh event sample");

        // First non-empty text fragment is at 1_100 + 300 = 1_400; completed at 2_400 -> 1_000ms.
        assert_eq!(dsh_event_sample.decode_ms, Some(1_000));
        assert_eq!(dsh_event_sample.output_tokens, Some(70));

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
    fn decode_duration_always_excludes_pre_ttft_latency_matching_dsh() {
        let mut tracker = SessionMetricsTracker::new(None);

        let _ = tracker.begin_turn(4, 1_000);
        // First token arrives after 9.02s TTFT; decode spans 10_020..10_740 = 720ms.
        let _ = tracker.record_thought_text_chunk("Short thought summary.", 10_020);
        let _ = tracker.record_model_text_chunk("Concise answer to the follow-up.", 10_300);
        let _ = tracker.record_model_text_chunk(" Done.", 10_740);

        let _ = tracker.record_usage_sample(
            &TurnUsageMetricsSample {
                scope: TurnUsageMetricsScope::Turn,
                total_input_tokens: Some(100_000),
                cached_read_tokens: Some(99_500),
                output_tokens: Some(360),
                thought_tokens: Some(300),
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
        assert_eq!(settled.output_tokens, Some(360));
        assert_eq!(settled.generation_ms, Some(720));
        assert_eq!(settled.tokens_per_sec, Some(500.0));
        assert!(!settled.tokens_per_sec_estimated);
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
        assert!((settled.tokens_per_sec.unwrap() - (260.0 / 3.0)).abs() < 1e-9);
    }

    #[test]
    fn resumed_session_cumulative_usage_anchors_baseline_without_historical_spike() {
        let mut tracker = SessionMetricsTracker::new(None);

        // Resumed historical turn (turn 5) receives a pre-output stale cumulative sample.
        let _ = tracker.begin_turn(5, 1_000);

        assert_eq!(
            tracker.record_usage_sample(
                &TurnUsageMetricsSample {
                    scope: TurnUsageMetricsScope::Step,
                    output_tokens: Some(1_350),
                    cumulative_output_tokens: Some(1_350),
                    ..TurnUsageMetricsSample::default()
                },
                1_050,
            ),
            MetricsUpdate::None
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
        assert_eq!(turn5.generation_ms, Some(1_000));
        assert!(!turn5.tokens_per_sec_estimated);

        // Resumed turn receiving only cumulative total (no step output_tokens) anchors baseline
        // without fabricating an estimated rate.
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

        assert_eq!(turn8.output_tokens, None);
        assert_eq!(turn8.tokens_per_sec, None);
        assert!(!turn8.tokens_per_sec_estimated);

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
        assert_eq!(turn9.generation_ms, Some(1_000));
        assert_eq!(turn9.tokens_per_sec, Some(80.0));
        assert!(!turn9.tokens_per_sec_estimated);
    }
}
