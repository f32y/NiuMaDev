//! Headless `npx ccusage@latest` runner, JSON extraction, and snapshot normalization.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, Days, Local, NaiveDate, TimeZone, Utc};
use nmd_agent_core::error::ChatError;
use nmd_agent_core::json_serde::{
    default_on_error, lenient_opt_f64, lenient_u64, lossy_vec, non_empty_trimmed, parse_map_ref,
    unique_non_empty_strings,
};
use nmd_agent_core::utils::{
    BoundedCommandError, BoundedCommandSpec, parse_embedded_json_object, run_bounded_command,
};
use nmd_platform::login_env::{LoginShellEnv, set_env_key};
use nmd_protocol::token_usage::{
    TOKEN_USAGE_MAX_RECENT_SESSIONS, TokenUsageAgentBreakdown, TokenUsageDayEntry,
    TokenUsageModelBreakdown, TokenUsageSessionEntry, TokenUsageSnapshot, TokenUsageStatus,
    TokenUsageTotals, TokenUsageUnavailableReason, clamp_token_usage_range_days,
};
use serde::Deserialize;
use serde::de::{DeserializeOwned, Deserializer};
use serde_json::{Map, Value};

pub const CCUSAGE_PACKAGE_SPEC: &str = "ccusage@latest";
pub const CCUSAGE_OFFLINE_PACKAGE_SPEC: &str = "ccusage";
pub const CCUSAGE_PROBE_TIMEOUT: Duration = Duration::from_secs(35);

const MAX_STDOUT_BYTES: usize = 8 * 1024 * 1024;
const MAX_STDERR_BYTES: usize = 32 * 1024;

const SILENT_NPX_ENV_OVERRIDES: &[(&str, &str)] = &[
    ("NO_COLOR", "1"),
    ("CI", "1"),
    ("npm_config_update_notifier", "false"),
    ("npm_config_fund", "false"),
    ("npm_config_audit", "false"),
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CcusageCommandOutput {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: Option<i32>,
}

#[derive(Debug)]
pub(crate) enum CcusageRunError {
    NotFound,
    Failed(ChatError),
}

/// Converts a millisecond UTC epoch timestamp into the host's local calendar date.
pub fn local_date_from_ms(now_ms: u64) -> NaiveDate {
    let millis = i64::try_from(now_ms).unwrap_or(i64::MAX);
    DateTime::<Utc>::from_timestamp_millis(millis)
        .map(|dt| dt.with_timezone(&Local).date_naive())
        .unwrap_or_else(|| Local::now().date_naive())
}

/// Computes the inclusive start date for a `range_days` window ending on `anchor`.
pub fn compute_since_date(range_days: u32, anchor: NaiveDate) -> NaiveDate {
    let clamped = clamp_token_usage_range_days(Some(range_days));
    let offset = u64::from(clamped.saturating_sub(1));
    anchor.checked_sub_days(Days::new(offset)).unwrap_or(anchor)
}

/// Formats a date as `YYYY-MM-DD`.
pub fn format_iso_date(date: NaiveDate) -> String {
    date.format("%Y-%m-%d").to_string()
}

/// Formats a date as `YYYYMMDD` for the `ccusage --since` CLI flag.
pub fn format_ccusage_date_arg(date: NaiveDate) -> String {
    date.format("%Y%m%d").to_string()
}

/// Builds the CLI arguments passed to `npx` for probing `ccusage`.
pub fn build_ccusage_args(
    since_date: NaiveDate,
    timezone: &str,
    include_sessions: bool,
    offline_npx: bool,
) -> Vec<String> {
    let mut args = if offline_npx {
        vec![
            "--yes".to_string(),
            "--offline".to_string(),
            CCUSAGE_OFFLINE_PACKAGE_SPEC.to_string(),
        ]
    } else {
        vec!["--yes".to_string(), CCUSAGE_PACKAGE_SPEC.to_string()]
    };

    args.extend([
        "--json".to_string(),
        "--by-agent".to_string(),
        "--offline".to_string(),
        "--no-color".to_string(),
        "--since".to_string(),
        format_ccusage_date_arg(since_date),
        "--timezone".to_string(),
        timezone.to_string(),
    ]);

    if include_sessions {
        args.push("--sections".to_string());
        args.push("daily,session".to_string());
    }

    args
}

/// Applies silent headless `npx` environment overrides plus harness-supplied silent probe
/// variables, removing Windows case-variants first.
pub fn apply_ccusage_env(env: &mut BTreeMap<String, String>, extra_silent_env: &[(&str, &str)]) {
    for &(key, value) in SILENT_NPX_ENV_OVERRIDES
        .iter()
        .chain(extra_silent_env.iter())
    {
        set_env_key(env, key, value);
    }
}

fn is_iso_day(raw: &str) -> bool {
    let bytes = raw.as_bytes();

    bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes[0..4].iter().all(u8::is_ascii_digit)
        && bytes[5..7].iter().all(u8::is_ascii_digit)
        && bytes[8..10].iter().all(u8::is_ascii_digit)
}

fn opt_lossy_vec<'de, D, T>(deserializer: D) -> Result<Option<Vec<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    let value = Value::deserialize(deserializer)?;

    let Some(items) = value.as_array() else {
        return Ok(None);
    };

    Ok(Some(
        items
            .iter()
            .filter_map(|item| T::deserialize(item).ok())
            .collect(),
    ))
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawTokenCounts {
    #[serde(deserialize_with = "lenient_u64")]
    input_tokens: u64,
    #[serde(deserialize_with = "lenient_u64")]
    output_tokens: u64,
    #[serde(deserialize_with = "lenient_u64")]
    cache_creation_tokens: u64,
    #[serde(deserialize_with = "lenient_u64")]
    cache_read_tokens: u64,
    #[serde(deserialize_with = "lenient_u64")]
    total_tokens: u64,
    #[serde(deserialize_with = "lenient_opt_f64")]
    cost: Option<f64>,
    #[serde(deserialize_with = "lenient_opt_f64")]
    total_cost: Option<f64>,
}

impl RawTokenCounts {
    fn effective_total_tokens(&self) -> u64 {
        let summed = self
            .input_tokens
            .saturating_add(self.output_tokens)
            .saturating_add(self.cache_creation_tokens)
            .saturating_add(self.cache_read_tokens);
        self.total_tokens.max(summed)
    }

    fn cost_prefer_cost(&self) -> f64 {
        self.cost
            .or(self.total_cost)
            .filter(|&v| v > 0.0)
            .unwrap_or(0.0)
    }

    fn cost_prefer_total(&self) -> f64 {
        self.total_cost
            .or(self.cost)
            .filter(|&v| v > 0.0)
            .unwrap_or(0.0)
    }

    fn into_agent_breakdown(
        self,
        agent: String,
        models_used: Vec<String>,
        model_breakdowns: Vec<TokenUsageModelBreakdown>,
    ) -> TokenUsageAgentBreakdown {
        TokenUsageAgentBreakdown {
            agent,
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            cache_creation_tokens: self.cache_creation_tokens,
            cache_read_tokens: self.cache_read_tokens,
            total_tokens: self.effective_total_tokens(),
            total_cost: self.cost_prefer_total(),
            models_used,
            model_breakdowns,
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawEntryMetadata {
    #[serde(deserialize_with = "unique_non_empty_strings")]
    agents: Vec<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    last_activity: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawModelBreakdown {
    #[serde(deserialize_with = "non_empty_trimmed")]
    model_name: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    model: Option<String>,
    #[serde(flatten)]
    counts: RawTokenCounts,
}

impl RawModelBreakdown {
    fn into_normalized(self) -> Option<TokenUsageModelBreakdown> {
        let model_name = self.model_name.or(self.model)?;

        Some(TokenUsageModelBreakdown {
            model_name,
            input_tokens: self.counts.input_tokens,
            output_tokens: self.counts.output_tokens,
            cache_creation_tokens: self.counts.cache_creation_tokens,
            cache_read_tokens: self.counts.cache_read_tokens,
            total_tokens: self.counts.effective_total_tokens(),
            cost: self.counts.cost_prefer_cost(),
        })
    }
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawAgentBreakdown {
    #[serde(deserialize_with = "non_empty_trimmed")]
    agent: Option<String>,
    #[serde(deserialize_with = "unique_non_empty_strings")]
    models_used: Vec<String>,
    #[serde(deserialize_with = "lossy_vec")]
    model_breakdowns: Vec<RawModelBreakdown>,
    #[serde(flatten)]
    counts: RawTokenCounts,
}

impl RawAgentBreakdown {
    fn into_normalized(self) -> Option<TokenUsageAgentBreakdown> {
        let agent = self.agent.filter(|val| val != "all")?;
        let model_breakdowns = normalize_model_breakdowns(self.model_breakdowns);
        let models_used = resolve_models_used(self.models_used, &model_breakdowns);
        Some(
            self.counts
                .into_agent_breakdown(agent, models_used, model_breakdowns),
        )
    }
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawDayEntry {
    #[serde(deserialize_with = "non_empty_trimmed")]
    period: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    date: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    agent: Option<String>,
    #[serde(deserialize_with = "unique_non_empty_strings")]
    models_used: Vec<String>,
    #[serde(deserialize_with = "lossy_vec")]
    model_breakdowns: Vec<RawModelBreakdown>,
    #[serde(deserialize_with = "default_on_error")]
    metadata: RawEntryMetadata,
    #[serde(deserialize_with = "lossy_vec")]
    agents: Vec<RawAgentBreakdown>,
    #[serde(flatten)]
    counts: RawTokenCounts,
}

impl RawDayEntry {
    fn into_normalized(self) -> Option<TokenUsageDayEntry> {
        let date = self.period.or(self.date).filter(|val| is_iso_day(val))?;
        let total_tokens = self.counts.effective_total_tokens();
        let total_cost = self.counts.cost_prefer_total();
        let model_breakdowns = normalize_model_breakdowns(self.model_breakdowns);
        let models_used = resolve_models_used(self.models_used, &model_breakdowns);

        let mut agents: Vec<TokenUsageAgentBreakdown> = self
            .agents
            .into_iter()
            .filter_map(RawAgentBreakdown::into_normalized)
            .collect();

        if agents.is_empty() && total_tokens > 0 {
            let fallback_agents = if !self.metadata.agents.is_empty() {
                self.metadata.agents
            } else if let Some(agent) = self.agent.filter(|a| a != "all") {
                vec![agent]
            } else {
                Vec::new()
            };

            // Fallback when `--by-agent` was omitted and only one agent contributed to this day.
            if fallback_agents.len() == 1 {
                agents.push(self.counts.into_agent_breakdown(
                    fallback_agents.into_iter().next().unwrap_or_default(),
                    models_used.clone(),
                    model_breakdowns.clone(),
                ));
            }
        }

        Some(TokenUsageDayEntry {
            date,
            input_tokens: self.counts.input_tokens,
            output_tokens: self.counts.output_tokens,
            cache_creation_tokens: self.counts.cache_creation_tokens,
            cache_read_tokens: self.counts.cache_read_tokens,
            total_tokens,
            total_cost,
            agents,
            models_used,
            model_breakdowns,
        })
    }
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RawSessionEntry {
    #[serde(deserialize_with = "non_empty_trimmed")]
    period: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    session_id: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    id: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    agent: Option<String>,
    #[serde(deserialize_with = "unique_non_empty_strings")]
    models_used: Vec<String>,
    #[serde(deserialize_with = "lossy_vec")]
    model_breakdowns: Vec<RawModelBreakdown>,
    #[serde(deserialize_with = "default_on_error")]
    metadata: RawEntryMetadata,
    #[serde(deserialize_with = "non_empty_trimmed")]
    last_activity: Option<String>,
    #[serde(deserialize_with = "non_empty_trimmed")]
    last_activity_at: Option<String>,
    #[serde(flatten)]
    counts: RawTokenCounts,
}

impl RawSessionEntry {
    fn into_normalized(self) -> Option<TokenUsageSessionEntry> {
        let session_id = self.period.or(self.session_id).or(self.id)?;

        let agent = self
            .agent
            .filter(|a| a != "all")
            .or_else(|| self.metadata.agents.into_iter().next())
            .unwrap_or_else(|| "unknown".to_string());

        let model_breakdowns = normalize_model_breakdowns(self.model_breakdowns);
        let models_used = resolve_models_used(self.models_used, &model_breakdowns);

        let last_activity_at = self
            .metadata
            .last_activity
            .or(self.last_activity)
            .or(self.last_activity_at);

        Some(TokenUsageSessionEntry {
            session_id,
            agent,
            last_activity_at,
            input_tokens: self.counts.input_tokens,
            output_tokens: self.counts.output_tokens,
            cache_creation_tokens: self.counts.cache_creation_tokens,
            cache_read_tokens: self.counts.cache_read_tokens,
            total_tokens: self.counts.effective_total_tokens(),
            total_cost: self.counts.cost_prefer_total(),
            models_used,
        })
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RawCcusagePayload {
    #[serde(deserialize_with = "opt_lossy_vec")]
    daily: Option<Vec<RawDayEntry>>,
    #[serde(deserialize_with = "default_on_error")]
    totals: Option<RawTokenCounts>,
    #[serde(deserialize_with = "opt_lossy_vec")]
    session: Option<Vec<RawSessionEntry>>,
    #[serde(deserialize_with = "opt_lossy_vec")]
    sessions: Option<Vec<RawSessionEntry>>,
}

fn resolve_models_used(
    raw_models: Vec<String>,
    model_breakdowns: &[TokenUsageModelBreakdown],
) -> Vec<String> {
    if raw_models.is_empty() {
        model_breakdowns
            .iter()
            .map(|entry| entry.model_name.clone())
            .collect()
    } else {
        raw_models
    }
}

fn normalize_model_breakdowns(raw: Vec<RawModelBreakdown>) -> Vec<TokenUsageModelBreakdown> {
    raw.into_iter()
        .filter_map(RawModelBreakdown::into_normalized)
        .collect()
}

fn sum_daily_totals(daily: &[TokenUsageDayEntry]) -> TokenUsageTotals {
    let mut totals = TokenUsageTotals::default();

    for day in daily {
        totals.input_tokens = totals.input_tokens.saturating_add(day.input_tokens);
        totals.output_tokens = totals.output_tokens.saturating_add(day.output_tokens);
        totals.cache_creation_tokens = totals
            .cache_creation_tokens
            .saturating_add(day.cache_creation_tokens);
        totals.cache_read_tokens = totals
            .cache_read_tokens
            .saturating_add(day.cache_read_tokens);
        totals.total_tokens = totals.total_tokens.saturating_add(day.total_tokens);
        totals.total_cost += day.total_cost;
    }

    totals
}

fn normalize_totals(
    raw_totals: Option<RawTokenCounts>,
    daily: &[TokenUsageDayEntry],
) -> TokenUsageTotals {
    let Some(counts) = raw_totals else {
        return sum_daily_totals(daily);
    };

    TokenUsageTotals {
        input_tokens: counts.input_tokens,
        output_tokens: counts.output_tokens,
        cache_creation_tokens: counts.cache_creation_tokens,
        cache_read_tokens: counts.cache_read_tokens,
        total_tokens: counts.effective_total_tokens(),
        total_cost: counts.cost_prefer_total(),
    }
}

fn parse_session_activity_ms(raw: Option<&str>) -> Option<u64> {
    let raw = raw?.trim();

    if raw.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return u64::try_from(dt.timestamp_millis()).ok();
    }

    // Fallback for plain YYYY-MM-DD dates emitted by older ccusage builds.
    let date = NaiveDate::parse_from_str(raw, "%Y-%m-%d").ok()?;
    let dt = date.and_hms_opt(0, 0, 0)?;
    u64::try_from(Utc.from_utc_datetime(&dt).timestamp_millis()).ok()
}

fn compare_session_recency(a: &TokenUsageSessionEntry, b: &TokenUsageSessionEntry) -> Ordering {
    let a_ms = parse_session_activity_ms(a.last_activity_at.as_deref());
    let b_ms = parse_session_activity_ms(b.last_activity_at.as_deref());

    match (a_ms, b_ms) {
        (Some(am), Some(bm)) if am != bm => bm.cmp(&am),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        _ => b
            .total_tokens
            .cmp(&a.total_tokens)
            .then_with(|| a.session_id.cmp(&b.session_id)),
    }
}

fn select_bounded_recent_sessions(
    sorted: &[TokenUsageSessionEntry],
    limit: usize,
) -> Vec<TokenUsageSessionEntry> {
    if sorted.len() <= limit {
        return sorted.to_vec();
    }

    let mut agent_order: Vec<String> = Vec::new();
    let mut by_agent: HashMap<String, Vec<usize>> = HashMap::new();

    for (idx, session) in sorted.iter().enumerate() {
        let key = session.agent.to_ascii_lowercase();

        by_agent
            .entry(key.clone())
            .or_insert_with(|| {
                agent_order.push(key);
                Vec::new()
            })
            .push(idx);
    }

    // Reserve a fair slice per agent so one high-volume agent cannot crowd out
    // recent sessions from other agents when filtering in Token Statistics.
    let per_agent_floor = (limit / by_agent.len().max(1)).clamp(1, 10);
    let mut selected_indices = HashSet::with_capacity(limit);

    for key in &agent_order {
        if let Some(bucket) = by_agent.get(key) {
            for &idx in bucket.iter().take(per_agent_floor) {
                if selected_indices.len() >= limit {
                    break;
                }
                selected_indices.insert(idx);
            }
        }
    }

    for idx in 0..sorted.len() {
        if selected_indices.len() >= limit {
            break;
        }
        selected_indices.insert(idx);
    }

    let mut selected: Vec<TokenUsageSessionEntry> = selected_indices
        .into_iter()
        .map(|idx| sorted[idx].clone())
        .collect();
    selected.sort_by(compare_session_recency);

    selected
}

/// Extracts the JSON object emitted by `ccusage`, tolerating leading `npx` banners or warnings.
pub fn parse_ccusage_json(stdout: &str) -> Option<Map<String, Value>> {
    parse_embedded_json_object(stdout)
}

/// Normalizes a parsed `ccusage` JSON object into a `TokenUsageSnapshot`.
pub fn normalize_ccusage_response(
    payload: Option<&Map<String, Value>>,
    range_days: u32,
    timezone: String,
    since_date: String,
    include_sessions: bool,
    checked_at_ms: u64,
) -> Result<TokenUsageSnapshot, ChatError> {
    let payload =
        payload.ok_or_else(|| ChatError::internal("ccusage returned empty or non-JSON output"))?;
    let parsed = parse_map_ref::<RawCcusagePayload>(payload).unwrap_or_default();

    let raw_daily = parsed.daily.ok_or_else(|| {
        ChatError::internal("ccusage JSON output did not contain a \"daily\" array")
    })?;

    let mut daily_by_date: BTreeMap<String, TokenUsageDayEntry> = BTreeMap::new();

    for entry in raw_daily {
        if let Some(normalized) = entry.into_normalized() {
            daily_by_date.insert(normalized.date.clone(), normalized);
        }
    }

    let daily: Vec<TokenUsageDayEntry> = daily_by_date.into_values().collect();
    let totals = normalize_totals(parsed.totals, &daily);
    let raw_sessions = parsed.session.or(parsed.sessions);
    let sessions_loaded = include_sessions && raw_sessions.is_some();

    let sessions = if let Some(items) = raw_sessions {
        let mut parsed_sessions: Vec<TokenUsageSessionEntry> = items
            .into_iter()
            .filter_map(RawSessionEntry::into_normalized)
            .collect();
        parsed_sessions.sort_by(compare_session_recency);
        select_bounded_recent_sessions(&parsed_sessions, TOKEN_USAGE_MAX_RECENT_SESSIONS)
    } else {
        Vec::new()
    };

    Ok(TokenUsageSnapshot {
        status: TokenUsageStatus::Ok,
        range_days,
        timezone,
        since_date,
        daily,
        totals,
        sessions,
        sessions_loaded,
        checked_at_ms,
        updated_at_ms: Some(checked_at_ms),
        unavailable_reason: None,
        error: None,
        retry_at_ms: None,
    })
}

async fn run_ccusage_command(
    executable: PathBuf,
    args: Vec<String>,
    cwd: &Path,
    env: &BTreeMap<String, String>,
    timeout_duration: Duration,
) -> Result<CcusageCommandOutput, CcusageRunError> {
    match run_bounded_command(BoundedCommandSpec {
        label: "ccusage",
        executable,
        args,
        cwd,
        env,
        timeout: timeout_duration,
        max_stdout_bytes: MAX_STDOUT_BYTES,
        max_stderr_bytes: MAX_STDERR_BYTES,
    })
    .await
    {
        Ok(output) => Ok(CcusageCommandOutput {
            stdout: output.stdout,
            stderr: output.stderr,
            exit_code: output.exit_code,
        }),
        Err(BoundedCommandError::NotFound) => Err(CcusageRunError::NotFound),
        Err(other) => Err(CcusageRunError::Failed(other.into_chat_error())),
    }
}

fn unavailable_npx_snapshot(
    range_days: u32,
    timezone: String,
    since_date: String,
    checked_at_ms: u64,
) -> TokenUsageSnapshot {
    TokenUsageSnapshot {
        status: TokenUsageStatus::Unavailable,
        range_days,
        timezone,
        since_date,
        daily: Vec::new(),
        totals: TokenUsageTotals::default(),
        sessions: Vec::new(),
        sessions_loaded: false,
        checked_at_ms,
        updated_at_ms: None,
        unavailable_reason: Some(TokenUsageUnavailableReason::NpxNotFound),
        error: None,
        retry_at_ms: None,
    }
}

/// Probes local token usage via `npx ccusage@latest`, falling back once to offline npx cache on failure.
pub async fn probe_ccusage_token_usage(
    context: super::service::ResolvedTokenUsageContext,
    now_ms: u64,
    range_days: u32,
    include_sessions: bool,
    timeout_duration: Duration,
) -> Result<TokenUsageSnapshot, ChatError> {
    let super::service::ResolvedTokenUsageContext {
        mut env,
        extra_silent_env,
        cwd,
        timezone,
    } = context;

    let range_days = clamp_token_usage_range_days(Some(range_days));
    let anchor = local_date_from_ms(now_ms);
    let since_date_obj = compute_since_date(range_days, anchor);
    let since_date = format_iso_date(since_date_obj);

    let Some(executable) = LoginShellEnv::resolve_executable("npx", &env) else {
        return Ok(unavailable_npx_snapshot(
            range_days, timezone, since_date, now_ms,
        ));
    };

    apply_ccusage_env(&mut env, &extra_silent_env);

    let attempt = |offline_npx: bool| {
        let executable = executable.clone();
        let cwd = cwd.clone();
        let env = env.clone();
        let timezone = timezone.clone();
        let since_date = since_date.clone();

        async move {
            let args = build_ccusage_args(since_date_obj, &timezone, include_sessions, offline_npx);
            let output =
                run_ccusage_command(executable, args, &cwd, &env, timeout_duration).await?;
            let payload = parse_ccusage_json(&output.stdout);

            if payload.is_none() {
                let stderr_trim = output.stderr.trim();
                let stdout_trim = output.stdout.trim();

                let detail = if !stderr_trim.is_empty() {
                    stderr_trim.to_string()
                } else if !stdout_trim.is_empty() {
                    stdout_trim.to_string()
                } else {
                    format!(
                        "ccusage exited with code {}",
                        output
                            .exit_code
                            .map(|c| c.to_string())
                            .unwrap_or_else(|| "unknown".to_string())
                    )
                };

                return Err(CcusageRunError::Failed(ChatError::internal(detail)));
            }

            normalize_ccusage_response(
                payload.as_ref(),
                range_days,
                timezone,
                since_date,
                include_sessions,
                now_ms,
            )
            .map_err(CcusageRunError::Failed)
        }
    };

    match attempt(false).await {
        Ok(snapshot) => Ok(snapshot),
        Err(CcusageRunError::NotFound) => Ok(unavailable_npx_snapshot(
            range_days, timezone, since_date, now_ms,
        )),
        Err(CcusageRunError::Failed(primary_error)) => {
            // Retry once against local npx cache when npm registry is unreachable offline.
            match attempt(true).await {
                Ok(snapshot) => Ok(snapshot),
                Err(_) => Err(primary_error),
            }
        }
    }
}
