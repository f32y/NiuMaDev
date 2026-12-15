//! Headless `npx ccusage@latest` runner, JSON extraction, and snapshot normalization.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Error as IoError, ErrorKind as IoErrorKind};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use chrono::{DateTime, Days, Local, NaiveDate, TimeZone, Utc};
#[cfg(windows)]
use nmd_platform::KillOnCloseJob;
use nmd_platform::login_env::{LoginShellEnv, set_env_key};
#[cfg(unix)]
use nmd_platform::process::send_process_group_signal;
use nmd_protocol::token_usage::{
    TOKEN_USAGE_MAX_RECENT_SESSIONS, TokenUsageAgentBreakdown, TokenUsageDayEntry,
    TokenUsageModelBreakdown, TokenUsageSessionEntry, TokenUsageSnapshot, TokenUsageStatus,
    TokenUsageTotals, TokenUsageUnavailableReason, clamp_token_usage_range_days,
};
use serde_json::{Map, Value};
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::time::timeout;

use crate::error::ChatError;
use crate::utils::{extract_str_any, parse_embedded_json_object};

pub const CCUSAGE_PACKAGE_SPEC: &str = "ccusage@latest";
pub const CCUSAGE_OFFLINE_PACKAGE_SPEC: &str = "ccusage";
pub const CCUSAGE_PROBE_TIMEOUT: Duration = Duration::from_secs(35);

const MAX_STDOUT_BYTES: usize = 8 * 1024 * 1024;
const MAX_STDERR_BYTES: usize = 32 * 1024;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const SILENT_NPX_ENV_OVERRIDES: &[(&str, &str)] = &[
    ("NO_COLOR", "1"),
    ("CI", "1"),
    ("npm_config_update_notifier", "false"),
    ("npm_config_fund", "false"),
    ("npm_config_audit", "false"),
    ("AGY_CLI_DISABLE_AUTO_UPDATE", "true"),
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

/// Applies silent headless `npx` environment overrides, removing Windows case-variants first.
pub fn apply_ccusage_env(env: &mut BTreeMap<String, String>) {
    for &(key, value) in SILENT_NPX_ENV_OVERRIDES {
        set_env_key(env, key, value);
    }
}

fn finite_non_negative_u64(value: Option<&Value>) -> u64 {
    let Some(val) = value else {
        return 0;
    };

    if let Some(u) = val.as_u64() {
        return u;
    }

    if let Some(i) = val.as_i64() {
        return u64::try_from(i).unwrap_or(0);
    }

    if let Some(f) = val.as_f64()
        && f.is_finite()
        && f > 0.0
    {
        return f.round() as u64;
    }

    0
}

fn finite_non_negative_f64(value: Option<&Value>) -> f64 {
    let Some(f) = value.and_then(Value::as_f64) else {
        return 0.0;
    };

    if f.is_finite() && f > 0.0 { f } else { 0.0 }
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

fn string_list(value: Option<&Value>) -> Vec<String> {
    let Some(items) = value.and_then(Value::as_array) else {
        return Vec::new();
    };

    let mut seen = HashSet::new();
    let mut out = Vec::new();

    for item in items {
        if let Some(token) = item
            .as_str()
            .map(str::trim)
            .filter(|val| !val.is_empty())
            .map(str::to_string)
            && seen.insert(token.clone())
        {
            out.push(token);
        }
    }

    out
}

fn normalize_model_breakdowns(raw: Option<&Value>) -> Vec<TokenUsageModelBreakdown> {
    let Some(items) = raw.and_then(Value::as_array) else {
        return Vec::new();
    };

    let mut out = Vec::new();

    for entry in items {
        let Some(record) = entry.as_object() else {
            continue;
        };

        let Some(model_name) = extract_str_any(record, &["modelName", "model"]) else {
            continue;
        };

        let input_tokens = finite_non_negative_u64(record.get("inputTokens"));
        let output_tokens = finite_non_negative_u64(record.get("outputTokens"));
        let cache_creation_tokens = finite_non_negative_u64(record.get("cacheCreationTokens"));
        let cache_read_tokens = finite_non_negative_u64(record.get("cacheReadTokens"));

        let summed = input_tokens
            .saturating_add(output_tokens)
            .saturating_add(cache_creation_tokens)
            .saturating_add(cache_read_tokens);

        let reported_total = finite_non_negative_u64(record.get("totalTokens"));

        out.push(TokenUsageModelBreakdown {
            model_name,
            input_tokens,
            output_tokens,
            cache_creation_tokens,
            cache_read_tokens,
            total_tokens: reported_total.max(summed),
            cost: finite_non_negative_f64(record.get("cost").or_else(|| record.get("totalCost"))),
        });
    }

    out
}

struct FallbackDayAgent<'a> {
    metadata_agents: &'a [String],
    input_tokens: u64,
    output_tokens: u64,
    cache_creation_tokens: u64,
    cache_read_tokens: u64,
    total_tokens: u64,
    total_cost: f64,
    models_used: &'a [String],
    model_breakdowns: &'a [TokenUsageModelBreakdown],
}

fn normalize_agent_breakdowns(
    raw_agents: Option<&Value>,
    fallback: &FallbackDayAgent<'_>,
) -> Vec<TokenUsageAgentBreakdown> {
    if let Some(items) = raw_agents.and_then(Value::as_array) {
        let mut out = Vec::new();

        for item in items {
            let Some(record) = item.as_object() else {
                continue;
            };

            let Some(agent) = extract_str_any(record, &["agent"]) else {
                continue;
            };

            if agent == "all" {
                continue;
            }

            let input_tokens = finite_non_negative_u64(record.get("inputTokens"));
            let output_tokens = finite_non_negative_u64(record.get("outputTokens"));
            let cache_creation_tokens = finite_non_negative_u64(record.get("cacheCreationTokens"));
            let cache_read_tokens = finite_non_negative_u64(record.get("cacheReadTokens"));

            let summed = input_tokens
                .saturating_add(output_tokens)
                .saturating_add(cache_creation_tokens)
                .saturating_add(cache_read_tokens);

            let total_tokens = finite_non_negative_u64(record.get("totalTokens")).max(summed);
            let model_breakdowns = normalize_model_breakdowns(record.get("modelBreakdowns"));
            let models_used = string_list(record.get("modelsUsed"));

            let effective_models = if models_used.is_empty() {
                model_breakdowns
                    .iter()
                    .map(|entry| entry.model_name.clone())
                    .collect()
            } else {
                models_used
            };

            out.push(TokenUsageAgentBreakdown {
                agent,
                input_tokens,
                output_tokens,
                cache_creation_tokens,
                cache_read_tokens,
                total_tokens,
                total_cost: finite_non_negative_f64(
                    record.get("totalCost").or_else(|| record.get("cost")),
                ),
                models_used: effective_models,
                model_breakdowns,
            });
        }

        if !out.is_empty() {
            return out;
        }
    }

    // Fallback when `--by-agent` was omitted and only one agent contributed to this day.
    if fallback.metadata_agents.len() == 1 && fallback.total_tokens > 0 {
        return vec![TokenUsageAgentBreakdown {
            agent: fallback.metadata_agents[0].clone(),
            input_tokens: fallback.input_tokens,
            output_tokens: fallback.output_tokens,
            cache_creation_tokens: fallback.cache_creation_tokens,
            cache_read_tokens: fallback.cache_read_tokens,
            total_tokens: fallback.total_tokens,
            total_cost: fallback.total_cost,
            models_used: fallback.models_used.to_vec(),
            model_breakdowns: fallback.model_breakdowns.to_vec(),
        }];
    }

    Vec::new()
}

fn normalize_day_entry(raw: &Value) -> Option<TokenUsageDayEntry> {
    let record = raw.as_object()?;
    let raw_date = extract_str_any(record, &["period", "date"])?;

    if !is_iso_day(&raw_date) {
        return None;
    }

    let input_tokens = finite_non_negative_u64(record.get("inputTokens"));
    let output_tokens = finite_non_negative_u64(record.get("outputTokens"));
    let cache_creation_tokens = finite_non_negative_u64(record.get("cacheCreationTokens"));
    let cache_read_tokens = finite_non_negative_u64(record.get("cacheReadTokens"));

    let summed = input_tokens
        .saturating_add(output_tokens)
        .saturating_add(cache_creation_tokens)
        .saturating_add(cache_read_tokens);

    let total_tokens = finite_non_negative_u64(record.get("totalTokens")).max(summed);

    let total_cost =
        finite_non_negative_f64(record.get("totalCost").or_else(|| record.get("cost")));

    let model_breakdowns = normalize_model_breakdowns(record.get("modelBreakdowns"));
    let raw_models = string_list(record.get("modelsUsed"));

    let models_used = if raw_models.is_empty() {
        model_breakdowns
            .iter()
            .map(|entry| entry.model_name.clone())
            .collect()
    } else {
        raw_models
    };

    let metadata = record.get("metadata").and_then(Value::as_object);
    let metadata_agents = string_list(metadata.and_then(|m| m.get("agents")));
    let explicit_agent = extract_str_any(record, &["agent"]);

    let fallback_agents = if !metadata_agents.is_empty() {
        metadata_agents
    } else if let Some(agent) = explicit_agent.filter(|a| a != "all") {
        vec![agent]
    } else {
        Vec::new()
    };

    let agents = normalize_agent_breakdowns(
        record.get("agents"),
        &FallbackDayAgent {
            metadata_agents: &fallback_agents,
            input_tokens,
            output_tokens,
            cache_creation_tokens,
            cache_read_tokens,
            total_tokens,
            total_cost,
            models_used: &models_used,
            model_breakdowns: &model_breakdowns,
        },
    );

    Some(TokenUsageDayEntry {
        date: raw_date,
        input_tokens,
        output_tokens,
        cache_creation_tokens,
        cache_read_tokens,
        total_tokens,
        total_cost,
        agents,
        models_used,
        model_breakdowns,
    })
}

fn normalize_session_entry(raw: &Value) -> Option<TokenUsageSessionEntry> {
    let record = raw.as_object()?;
    let session_id = extract_str_any(record, &["period", "sessionId", "id"])?;

    let metadata = record.get("metadata").and_then(Value::as_object);
    let metadata_agents = string_list(metadata.and_then(|m| m.get("agents")));
    let raw_agent = extract_str_any(record, &["agent"]);

    let agent = match raw_agent {
        Some(a) if a != "all" => a,
        _ => metadata_agents
            .first()
            .cloned()
            .unwrap_or_else(|| "unknown".to_string()),
    };

    let input_tokens = finite_non_negative_u64(record.get("inputTokens"));
    let output_tokens = finite_non_negative_u64(record.get("outputTokens"));
    let cache_creation_tokens = finite_non_negative_u64(record.get("cacheCreationTokens"));
    let cache_read_tokens = finite_non_negative_u64(record.get("cacheReadTokens"));

    let summed = input_tokens
        .saturating_add(output_tokens)
        .saturating_add(cache_creation_tokens)
        .saturating_add(cache_read_tokens);

    let total_tokens = finite_non_negative_u64(record.get("totalTokens")).max(summed);

    let total_cost =
        finite_non_negative_f64(record.get("totalCost").or_else(|| record.get("cost")));

    let model_breakdowns = normalize_model_breakdowns(record.get("modelBreakdowns"));
    let raw_models = string_list(record.get("modelsUsed"));

    let models_used = if raw_models.is_empty() {
        model_breakdowns
            .iter()
            .map(|entry| entry.model_name.clone())
            .collect()
    } else {
        raw_models
    };

    let last_activity_at = metadata
        .and_then(|m| extract_str_any(m, &["lastActivity"]))
        .or_else(|| extract_str_any(record, &["lastActivity", "lastActivityAt"]));

    Some(TokenUsageSessionEntry {
        session_id,
        agent,
        last_activity_at,
        input_tokens,
        output_tokens,
        cache_creation_tokens,
        cache_read_tokens,
        total_tokens,
        total_cost,
        models_used,
    })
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

fn normalize_totals(raw_totals: Option<&Value>, daily: &[TokenUsageDayEntry]) -> TokenUsageTotals {
    let Some(record) = raw_totals.and_then(Value::as_object) else {
        return sum_daily_totals(daily);
    };

    let input_tokens = finite_non_negative_u64(record.get("inputTokens"));
    let output_tokens = finite_non_negative_u64(record.get("outputTokens"));
    let cache_creation_tokens = finite_non_negative_u64(record.get("cacheCreationTokens"));
    let cache_read_tokens = finite_non_negative_u64(record.get("cacheReadTokens"));

    let summed = input_tokens
        .saturating_add(output_tokens)
        .saturating_add(cache_creation_tokens)
        .saturating_add(cache_read_tokens);

    let total_tokens = finite_non_negative_u64(record.get("totalTokens")).max(summed);

    let total_cost =
        finite_non_negative_f64(record.get("totalCost").or_else(|| record.get("cost")));

    TokenUsageTotals {
        input_tokens,
        output_tokens,
        cache_creation_tokens,
        cache_read_tokens,
        total_tokens,
        total_cost,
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

    let raw_daily = payload
        .get("daily")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ChatError::internal("ccusage JSON output did not contain a \"daily\" array")
        })?;

    let mut daily_by_date: BTreeMap<String, TokenUsageDayEntry> = BTreeMap::new();

    for item in raw_daily {
        if let Some(normalized) = normalize_day_entry(item) {
            daily_by_date.insert(normalized.date.clone(), normalized);
        }
    }

    let daily: Vec<TokenUsageDayEntry> = daily_by_date.into_values().collect();
    let totals = normalize_totals(payload.get("totals"), &daily);

    let raw_sessions = payload
        .get("session")
        .and_then(Value::as_array)
        .or_else(|| payload.get("sessions").and_then(Value::as_array));

    let sessions_loaded = include_sessions && raw_sessions.is_some();

    let sessions = if let Some(items) = raw_sessions {
        let mut parsed: Vec<TokenUsageSessionEntry> =
            items.iter().filter_map(normalize_session_entry).collect();

        parsed.sort_by(compare_session_recency);

        select_bounded_recent_sessions(&parsed, TOKEN_USAGE_MAX_RECENT_SESSIONS)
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

/// Drop guard that terminates an entire subprocess tree when a probe times out or is aborted.
struct ChildTreeGuard {
    #[cfg(windows)]
    _job: Option<KillOnCloseJob>,
    #[cfg(unix)]
    pgid: Option<u32>,
    #[cfg(unix)]
    disarmed: bool,
}

impl ChildTreeGuard {
    #[cfg(windows)]
    fn attach(child: &Child) -> Self {
        use std::os::windows::io::RawHandle;

        let job = KillOnCloseJob::new().ok();

        if let (Some(job_ref), Some(raw_handle)) = (job.as_ref(), child.raw_handle()) {
            let handle: RawHandle = raw_handle;

            // SAFETY: `child` owns a live Win32 process handle during `attach`.
            let _ = unsafe { job_ref.assign_handle(handle.cast()) };
        }

        Self { _job: job }
    }

    #[cfg(unix)]
    fn attach(child: &Child) -> Self {
        Self {
            pgid: child.id(),
            disarmed: false,
        }
    }

    #[cfg(not(any(windows, unix)))]
    fn attach(_child: &Child) -> Self {
        Self {}
    }

    fn disarm(&mut self) {
        #[cfg(unix)]
        {
            self.disarmed = true;
        }
    }
}

#[cfg(unix)]
impl Drop for ChildTreeGuard {
    fn drop(&mut self) {
        if !self.disarmed
            && let Some(pgid) = self.pgid
        {
            let _ = send_process_group_signal(pgid, libc::SIGTERM);
        }
    }
}

async fn run_ccusage_command(
    executable: PathBuf,
    args: Vec<String>,
    cwd: &Path,
    env: &BTreeMap<String, String>,
    timeout_duration: Duration,
) -> Result<CcusageCommandOutput, CcusageRunError> {
    let (program, final_args) =
        LoginShellEnv::prepare_command_with_windows_shim(executable, args, env);

    let mut command = Command::new(&program);

    command
        .args(&final_args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .env_clear()
        .envs(env);

    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);

    #[cfg(unix)]
    command.process_group(0);

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) if err.kind() == IoErrorKind::NotFound => {
            return Err(CcusageRunError::NotFound);
        }
        Err(err) => {
            return Err(CcusageRunError::Failed(ChatError::internal(format!(
                "Failed to spawn ccusage command: {err}"
            ))));
        }
    };

    let mut tree_guard = ChildTreeGuard::attach(&child);

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let run_fut = async {
        let stdout_task = async {
            let mut buf = Vec::new();

            if let Some(mut reader) = stdout_pipe {
                let mut limited = (&mut reader).take((MAX_STDOUT_BYTES + 1) as u64);

                limited.read_to_end(&mut buf).await?;

                if buf.len() > MAX_STDOUT_BYTES {
                    return Err(IoError::other(
                        "ccusage output exceeded maximum buffer size",
                    ));
                }
            }

            Ok::<String, IoError>(String::from_utf8_lossy(&buf).into_owned())
        };

        let stderr_task = async {
            let mut buf = Vec::new();

            if let Some(mut reader) = stderr_pipe {
                let mut limited = (&mut reader).take(MAX_STDERR_BYTES as u64);

                let _ = limited.read_to_end(&mut buf).await;
            }

            String::from_utf8_lossy(&buf).into_owned()
        };

        let (stdout_res, stderr_str, status_res) =
            tokio::join!(stdout_task, stderr_task, child.wait());

        let stdout_str = stdout_res
            .map_err(|err| ChatError::internal(format!("ccusage stdout error: {err}")))?;

        let status =
            status_res.map_err(|err| ChatError::internal(format!("ccusage wait error: {err}")))?;

        Ok::<CcusageCommandOutput, ChatError>(CcusageCommandOutput {
            stdout: stdout_str,
            stderr: stderr_str,
            exit_code: status.code(),
        })
    };

    match timeout(timeout_duration, run_fut).await {
        Ok(Ok(output)) => {
            tree_guard.disarm();

            Ok(output)
        }
        Ok(Err(err)) => Err(CcusageRunError::Failed(err)),
        Err(_) => {
            let _ = child.kill().await;

            Err(CcusageRunError::Failed(ChatError::internal(format!(
                "ccusage command timed out after {}ms",
                timeout_duration.as_millis()
            ))))
        }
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
    mut env: BTreeMap<String, String>,
    cwd: PathBuf,
    now_ms: u64,
    range_days: u32,
    timezone: String,
    include_sessions: bool,
    timeout_duration: Duration,
) -> Result<TokenUsageSnapshot, ChatError> {
    let range_days = clamp_token_usage_range_days(Some(range_days));
    let anchor = local_date_from_ms(now_ms);
    let since_date_obj = compute_since_date(range_days, anchor);
    let since_date = format_iso_date(since_date_obj);

    let Some(executable) = LoginShellEnv::resolve_executable("npx", &env) else {
        return Ok(unavailable_npx_snapshot(
            range_days, timezone, since_date, now_ms,
        ));
    };

    apply_ccusage_env(&mut env);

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
