//! Pure view-model aggregation and formatting helpers for Token Statistics and sidebar readouts.

pub(crate) use nmd_base::format::format_integer_grouped as format_integer_tokens;

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Days, Local, NaiveDate};
use gpui::Hsla;
use nmd_i18n::ResolvedLocale;
use nmd_protocol::token_usage::{
    TokenUsageAgentBreakdown, TokenUsageDayEntry, TokenUsageModelBreakdown, TokenUsageSessionEntry,
    TokenUsageSnapshot,
};
use nmd_ui::Theme;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TokenHeatmapIntensity {
    Zero,
    One,
    Two,
    Three,
    Four,
}

pub(crate) fn compute_heatmap_intensity(value: u64, max_value: u64) -> TokenHeatmapIntensity {
    if value == 0 || max_value == 0 {
        return TokenHeatmapIntensity::Zero;
    }

    let ratio = value as f64 / max_value as f64;

    if ratio <= 0.25 {
        TokenHeatmapIntensity::One
    } else if ratio <= 0.5 {
        TokenHeatmapIntensity::Two
    } else if ratio <= 0.75 {
        TokenHeatmapIntensity::Three
    } else {
        TokenHeatmapIntensity::Four
    }
}

pub(crate) fn heatmap_intensity_colors(
    intensity: TokenHeatmapIntensity,
    theme: &Theme,
) -> (Hsla, Hsla) {
    match intensity {
        TokenHeatmapIntensity::Zero => (theme.bg_control.opacity(0.55), theme.border_subtle),
        TokenHeatmapIntensity::One => (theme.accent.opacity(0.22), theme.accent.opacity(0.30)),
        TokenHeatmapIntensity::Two => (theme.accent.opacity(0.45), theme.accent.opacity(0.50)),
        TokenHeatmapIntensity::Three => (theme.accent.opacity(0.70), theme.accent.opacity(0.72)),
        TokenHeatmapIntensity::Four => (theme.accent, theme.accent),
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TokenHeatmapDay {
    pub(crate) date: String,
    pub(crate) total_tokens: u64,
    pub(crate) total_cost: f64,
    pub(crate) intensity: TokenHeatmapIntensity,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TokenDailyChartPoint {
    pub(crate) date: String,
    pub(crate) input_tokens: u64,
    pub(crate) output_tokens: u64,
    pub(crate) cache_tokens: u64,
    pub(crate) other_tokens: u64,
    pub(crate) total_tokens: u64,
    pub(crate) total_cost: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TokenAgentSummaryRow {
    pub(crate) agent: String,
    pub(crate) label: String,
    pub(crate) total_tokens: u64,
    pub(crate) input_tokens: u64,
    pub(crate) output_tokens: u64,
    pub(crate) cache_tokens: u64,
    pub(crate) total_cost: f64,
    pub(crate) active_days: usize,
    pub(crate) top_model: Option<String>,
    pub(crate) share: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TokenModelSummaryRow {
    pub(crate) model_name: String,
    pub(crate) total_tokens: u64,
    pub(crate) input_tokens: u64,
    pub(crate) output_tokens: u64,
    pub(crate) cache_tokens: u64,
    pub(crate) cost: f64,
    pub(crate) active_days: usize,
    pub(crate) share: f64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct TokenStatsTotals {
    pub(crate) input_tokens: u64,
    pub(crate) output_tokens: u64,
    pub(crate) cache_read_tokens: u64,
    pub(crate) cache_creation_tokens: u64,
    pub(crate) cache_tokens: u64,
    pub(crate) other_tokens: u64,
    pub(crate) total_tokens: u64,
    pub(crate) total_cost: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TokenStatsViewModel {
    pub(crate) available_agents: Vec<String>,
    pub(crate) effective_agent: String,
    pub(crate) today_key: String,
    pub(crate) today_tokens: u64,
    pub(crate) today_cost: f64,
    pub(crate) totals: TokenStatsTotals,
    pub(crate) active_days: usize,
    pub(crate) cache_share: Option<f64>,
    pub(crate) best_day: Option<TokenHeatmapDay>,
    pub(crate) heatmap_days: Vec<TokenHeatmapDay>,
    pub(crate) chart_days: Vec<TokenDailyChartPoint>,
    pub(crate) agent_rows: Vec<TokenAgentSummaryRow>,
    pub(crate) model_rows: Vec<TokenModelSummaryRow>,
    pub(crate) top_model: Option<String>,
    pub(crate) recent_sessions: Vec<TokenUsageSessionEntry>,
}

/// Maps a ccusage agent slug into a human-friendly display name.
pub(crate) fn format_agent_display_name(agent: &str) -> String {
    let key = agent.trim().to_ascii_lowercase();

    match key.as_str() {
        "antigravity" | "agy" => "Antigravity".to_string(),
        "claude" | "claudecode" | "claude-code" => "Claude Code".to_string(),
        "codex" => "Codex".to_string(),
        "dsh" | "deepseek" => "DeepSeek Harness".to_string(),
        "gemini" | "geminicli" | "gemini-cli" => "Gemini CLI".to_string(),
        "opencode" => "OpenCode".to_string(),
        "copilot" | "githubcopilot" => "GitHub Copilot".to_string(),
        "amp" => "Amp".to_string(),
        "droid" => "Droid".to_string(),
        "goose" => "Goose".to_string(),
        "cline" => "Cline".to_string(),
        "grok" => "Grok".to_string(),
        "kimi" => "Kimi".to_string(),
        "qwen" => "Qwen".to_string(),
        "cursor" => "Cursor".to_string(),
        "windsurf" => "Windsurf".to_string(),
        "kiro" => "Kiro".to_string(),
        "openclaw" => "OpenClaw".to_string(),
        "hermes" => "Hermes".to_string(),
        "kilo" => "Kilo".to_string(),
        "pi" => "Pi Agent".to_string(),
        "codebuff" => "Codebuff".to_string(),
        "zcode" => "ZCode".to_string(),
        "roocode" | "roo" => "Roo Code".to_string(),
        "" => "Unknown".to_string(),
        other => {
            let mut chars = other.chars();

            match chars.next() {
                Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
                None => "Unknown".to_string(),
            }
        }
    }
}

/// Formats a USD cost with 2 decimal places (or 3 for sub-cent non-zero amounts).
pub(crate) fn format_usd_cost(cost: f64) -> String {
    let safe = if cost.is_finite() && cost > 0.0 {
        cost
    } else {
        0.0
    };

    if safe > 0.0 && safe < 0.01 {
        format!("${safe:.3}")
    } else {
        format!("${safe:.2}")
    }
}

/// Formats `YYYY-MM-DD` into a localized short month/day label (e.g. `Dec 15` / `12月15日`).
pub(crate) fn format_short_date_label(day: &str, locale: ResolvedLocale) -> String {
    let Some(date) = NaiveDate::parse_from_str(day, "%Y-%m-%d").ok() else {
        return day.get(5..).unwrap_or(day).to_string();
    };

    match locale {
        ResolvedLocale::ZhCn => format!("{}月{}日", date.format("%-m"), date.format("%-d")),
        ResolvedLocale::En => date.format("%b %-d").to_string(),
    }
}

/// Formats a session ISO timestamp into a concise local date+time string.
pub(crate) fn format_session_timestamp(iso: Option<&str>, locale: ResolvedLocale) -> String {
    let Some(raw) = iso.map(str::trim).filter(|s| !s.is_empty()) else {
        return "—".to_string();
    };

    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        let local = dt.with_timezone(&Local);

        return match locale {
            ResolvedLocale::ZhCn => local.format("%m/%d %H:%M").to_string(),
            ResolvedLocale::En => local.format("%b %-d, %H:%M").to_string(),
        };
    }

    if let Ok(date) = NaiveDate::parse_from_str(raw, "%Y-%m-%d") {
        return format_short_date_label(&date.format("%Y-%m-%d").to_string(), locale);
    }

    raw.to_string()
}

/// Parses a session activity timestamp into its local calendar date for range filtering.
fn session_activity_local_date(iso: Option<&str>) -> Option<NaiveDate> {
    let raw = iso.map(str::trim).filter(|s| !s.is_empty())?;

    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return Some(dt.with_timezone(&Local).date_naive());
    }

    NaiveDate::parse_from_str(raw, "%Y-%m-%d").ok()
}

/// Returns the daily entry matching `anchor_date` (or today in local time) if present.
pub(crate) fn get_today_day_entry(
    snapshot: &TokenUsageSnapshot,
    anchor_date: NaiveDate,
) -> Option<&TokenUsageDayEntry> {
    let today_key = anchor_date.format("%Y-%m-%d").to_string();

    snapshot
        .daily
        .iter()
        .rev()
        .find(|entry| entry.date == today_key)
}

fn build_date_window_keys(day_count: u32, anchor: NaiveDate) -> Vec<String> {
    let count = day_count.max(1);

    let mut keys = Vec::with_capacity(count as usize);

    for offset in (0..count).rev() {
        let date = anchor
            .checked_sub_days(Days::new(u64::from(offset)))
            .unwrap_or(anchor);

        keys.push(date.format("%Y-%m-%d").to_string());
    }

    keys
}

struct ScopedDaySlice<'a> {
    date: &'a str,
    input_tokens: u64,
    output_tokens: u64,
    cache_read_tokens: u64,
    cache_creation_tokens: u64,
    total_tokens: u64,
    total_cost: f64,
    model_breakdowns: &'a [TokenUsageModelBreakdown],
}

fn extract_scoped_day<'a>(
    day: &'a TokenUsageDayEntry,
    selected_agent: &str,
) -> Option<ScopedDaySlice<'a>> {
    if selected_agent == "all" {
        return Some(ScopedDaySlice {
            date: &day.date,
            input_tokens: day.input_tokens,
            output_tokens: day.output_tokens,
            cache_read_tokens: day.cache_read_tokens,
            cache_creation_tokens: day.cache_creation_tokens,
            total_tokens: day.total_tokens,
            total_cost: day.total_cost,
            model_breakdowns: &day.model_breakdowns,
        });
    }

    let matched = day
        .agents
        .iter()
        .find(|entry| entry.agent.eq_ignore_ascii_case(selected_agent))?;

    Some(ScopedDaySlice {
        date: &day.date,
        input_tokens: matched.input_tokens,
        output_tokens: matched.output_tokens,
        cache_read_tokens: matched.cache_read_tokens,
        cache_creation_tokens: matched.cache_creation_tokens,
        total_tokens: matched.total_tokens,
        total_cost: matched.total_cost,
        model_breakdowns: &matched.model_breakdowns,
    })
}

fn accumulate_agent_model_tokens(
    model_tokens: &mut HashMap<String, u64>,
    agent_entry: &TokenUsageAgentBreakdown,
) {
    if !agent_entry.model_breakdowns.is_empty() {
        for model in &agent_entry.model_breakdowns {
            *model_tokens.entry(model.model_name.clone()).or_insert(0) += model.total_tokens;
        }

        return;
    }

    for model_name in &agent_entry.models_used {
        model_tokens.entry(model_name.clone()).or_insert(0);
    }
}

struct AgentAgg {
    agent: String,
    total_tokens: u64,
    input_tokens: u64,
    output_tokens: u64,
    cache_tokens: u64,
    total_cost: f64,
    days: HashSet<String>,
    model_tokens: HashMap<String, u64>,
}

struct ModelAgg {
    model_name: String,
    total_tokens: u64,
    input_tokens: u64,
    output_tokens: u64,
    cache_tokens: u64,
    cost: f64,
    days: HashSet<String>,
}

/// Builds the full derived view model for the Token Statistics settings dashboard.
pub(crate) fn build_token_stats_view_model(
    snapshot: &TokenUsageSnapshot,
    range_days: u32,
    selected_agent: &str,
    anchor_date: NaiveDate,
) -> TokenStatsViewModel {
    let today_key = anchor_date.format("%Y-%m-%d").to_string();
    let window_days = range_days.max(1);

    let window_start_date = anchor_date
        .checked_sub_days(Days::new(u64::from(window_days - 1)))
        .unwrap_or(anchor_date);

    let window_keys = build_date_window_keys(window_days, anchor_date);
    let window_key_set: HashSet<&str> = window_keys.iter().map(String::as_str).collect();

    let daily_in_window: Vec<&TokenUsageDayEntry> = snapshot
        .daily
        .iter()
        .filter(|day| window_key_set.contains(day.date.as_str()))
        .collect();

    // Aggregate per-agent summaries across the full selected date window (independent of filter).
    let mut agent_agg: HashMap<String, AgentAgg> = HashMap::new();
    let mut all_window_total_tokens: u64 = 0;

    for day in &daily_in_window {
        all_window_total_tokens = all_window_total_tokens.saturating_add(day.total_tokens);

        for agent_entry in &day.agents {
            let key = agent_entry.agent.to_ascii_lowercase();

            let agg = agent_agg.entry(key).or_insert_with(|| AgentAgg {
                agent: agent_entry.agent.clone(),
                total_tokens: 0,
                input_tokens: 0,
                output_tokens: 0,
                cache_tokens: 0,
                total_cost: 0.0,
                days: HashSet::new(),
                model_tokens: HashMap::new(),
            });

            agg.total_tokens = agg.total_tokens.saturating_add(agent_entry.total_tokens);
            agg.input_tokens = agg.input_tokens.saturating_add(agent_entry.input_tokens);
            agg.output_tokens = agg.output_tokens.saturating_add(agent_entry.output_tokens);

            agg.cache_tokens = agg.cache_tokens.saturating_add(
                agent_entry
                    .cache_read_tokens
                    .saturating_add(agent_entry.cache_creation_tokens),
            );

            agg.total_cost += agent_entry.total_cost;

            if agent_entry.total_tokens > 0 {
                agg.days.insert(day.date.clone());
            }

            accumulate_agent_model_tokens(&mut agg.model_tokens, agent_entry);
        }
    }

    let mut agent_entries: Vec<AgentAgg> = agent_agg.into_values().collect();

    agent_entries.sort_by(|a, b| {
        b.total_tokens
            .cmp(&a.total_tokens)
            .then_with(|| a.agent.cmp(&b.agent))
    });

    let agent_rows: Vec<TokenAgentSummaryRow> = agent_entries
        .into_iter()
        .map(|agg| {
            let top_model = agg
                .model_tokens
                .into_iter()
                .max_by(|(name_a, tok_a), (name_b, tok_b)| {
                    tok_a.cmp(tok_b).then_with(|| name_b.cmp(name_a))
                })
                .map(|(name, _)| name);

            let share = if all_window_total_tokens > 0 {
                agg.total_tokens as f64 / all_window_total_tokens as f64
            } else {
                0.0
            };

            TokenAgentSummaryRow {
                label: format_agent_display_name(&agg.agent),
                agent: agg.agent,
                total_tokens: agg.total_tokens,
                input_tokens: agg.input_tokens,
                output_tokens: agg.output_tokens,
                cache_tokens: agg.cache_tokens,
                total_cost: agg.total_cost,
                active_days: agg.days.len(),
                top_model,
                share,
            }
        })
        .collect();

    let available_agents: Vec<String> = agent_rows.iter().map(|row| row.agent.clone()).collect();

    let effective_agent = if selected_agent == "all"
        || available_agents
            .iter()
            .any(|agent| agent.eq_ignore_ascii_case(selected_agent))
    {
        selected_agent.to_string()
    } else {
        "all".to_string()
    };

    // Build scoped daily map + totals + model breakdowns for the active filter.
    let mut scoped_by_date: HashMap<&str, ScopedDaySlice<'_>> = HashMap::new();
    let mut input_tokens: u64 = 0;
    let mut output_tokens: u64 = 0;
    let mut cache_read_tokens: u64 = 0;
    let mut cache_creation_tokens: u64 = 0;
    let mut total_tokens: u64 = 0;
    let mut total_cost: f64 = 0.0;
    let mut active_days: usize = 0;
    let mut model_agg: HashMap<String, ModelAgg> = HashMap::new();

    for day in &daily_in_window {
        let Some(slice) = extract_scoped_day(day, &effective_agent) else {
            continue;
        };

        input_tokens = input_tokens.saturating_add(slice.input_tokens);
        output_tokens = output_tokens.saturating_add(slice.output_tokens);
        cache_read_tokens = cache_read_tokens.saturating_add(slice.cache_read_tokens);
        cache_creation_tokens = cache_creation_tokens.saturating_add(slice.cache_creation_tokens);
        total_tokens = total_tokens.saturating_add(slice.total_tokens);
        total_cost += slice.total_cost;

        if slice.total_tokens > 0 {
            active_days += 1;
        }

        for model in slice.model_breakdowns {
            let agg = model_agg
                .entry(model.model_name.clone())
                .or_insert_with(|| ModelAgg {
                    model_name: model.model_name.clone(),
                    total_tokens: 0,
                    input_tokens: 0,
                    output_tokens: 0,
                    cache_tokens: 0,
                    cost: 0.0,
                    days: HashSet::new(),
                });

            agg.total_tokens = agg.total_tokens.saturating_add(model.total_tokens);
            agg.input_tokens = agg.input_tokens.saturating_add(model.input_tokens);
            agg.output_tokens = agg.output_tokens.saturating_add(model.output_tokens);

            agg.cache_tokens = agg.cache_tokens.saturating_add(
                model
                    .cache_read_tokens
                    .saturating_add(model.cache_creation_tokens),
            );

            agg.cost += model.cost;

            if model.total_tokens > 0 {
                agg.days.insert(slice.date.to_string());
            }
        }

        scoped_by_date.insert(slice.date, slice);
    }

    let cache_tokens = cache_read_tokens.saturating_add(cache_creation_tokens);

    let known_parts = input_tokens
        .saturating_add(output_tokens)
        .saturating_add(cache_tokens);

    let other_tokens = total_tokens.saturating_sub(known_parts);
    let cache_share = (total_tokens > 0).then(|| cache_tokens as f64 / total_tokens as f64);

    let max_day_tokens = scoped_by_date
        .values()
        .map(|s| s.total_tokens)
        .max()
        .unwrap_or(0);

    let mut best_day: Option<TokenHeatmapDay> = None;

    let heatmap_days: Vec<TokenHeatmapDay> = window_keys
        .iter()
        .map(|date| {
            let slice = scoped_by_date.get(date.as_str());
            let day_tokens = slice.map_or(0, |s| s.total_tokens);

            let point = TokenHeatmapDay {
                date: date.clone(),
                total_tokens: day_tokens,
                total_cost: slice.map_or(0.0, |s| s.total_cost),
                intensity: compute_heatmap_intensity(day_tokens, max_day_tokens),
            };

            if day_tokens > 0
                && best_day
                    .as_ref()
                    .is_none_or(|best| day_tokens > best.total_tokens)
            {
                best_day = Some(point.clone());
            }

            point
        })
        .collect();

    let chart_keys = build_date_window_keys(range_days.min(10), anchor_date);

    let chart_days: Vec<TokenDailyChartPoint> = chart_keys
        .into_iter()
        .map(|date| {
            let Some(slice) = scoped_by_date.get(date.as_str()) else {
                return TokenDailyChartPoint {
                    date,
                    input_tokens: 0,
                    output_tokens: 0,
                    cache_tokens: 0,
                    other_tokens: 0,
                    total_tokens: 0,
                    total_cost: 0.0,
                };
            };

            let day_cache = slice
                .cache_read_tokens
                .saturating_add(slice.cache_creation_tokens);

            let day_known = slice
                .input_tokens
                .saturating_add(slice.output_tokens)
                .saturating_add(day_cache);

            let day_other = slice.total_tokens.saturating_sub(day_known);

            TokenDailyChartPoint {
                date,
                input_tokens: slice.input_tokens,
                output_tokens: slice.output_tokens,
                cache_tokens: day_cache,
                other_tokens: day_other,
                total_tokens: slice.total_tokens,
                total_cost: slice.total_cost,
            }
        })
        .collect();

    let model_total_tokens: u64 = model_agg.values().map(|item| item.total_tokens).sum();

    let model_denom = if model_total_tokens > 0 {
        model_total_tokens
    } else {
        total_tokens
    };

    let mut model_entries: Vec<ModelAgg> = model_agg.into_values().collect();

    model_entries.sort_by(|a, b| {
        b.total_tokens
            .cmp(&a.total_tokens)
            .then_with(|| a.model_name.cmp(&b.model_name))
    });

    let model_rows: Vec<TokenModelSummaryRow> = model_entries
        .into_iter()
        .map(|agg| TokenModelSummaryRow {
            model_name: agg.model_name,
            total_tokens: agg.total_tokens,
            input_tokens: agg.input_tokens,
            output_tokens: agg.output_tokens,
            cache_tokens: agg.cache_tokens,
            cost: agg.cost,
            active_days: agg.days.len(),
            share: if model_denom > 0 {
                agg.total_tokens as f64 / model_denom as f64
            } else {
                0.0
            },
        })
        .collect();

    let top_model = model_rows.first().map(|row| row.model_name.clone());
    let today_slice = scoped_by_date.get(today_key.as_str());

    let recent_sessions: Vec<TokenUsageSessionEntry> = snapshot
        .sessions
        .iter()
        .filter(|session| {
            let agent_matches =
                effective_agent == "all" || session.agent.eq_ignore_ascii_case(&effective_agent);

            if !agent_matches {
                return false;
            }

            match session_activity_local_date(session.last_activity_at.as_deref()) {
                Some(date) => date >= window_start_date && date <= anchor_date,
                None => window_days > 1,
            }
        })
        .cloned()
        .collect();

    TokenStatsViewModel {
        available_agents,
        effective_agent,
        today_key,
        today_tokens: today_slice.map_or(0, |s| s.total_tokens),
        today_cost: today_slice.map_or(0.0, |s| s.total_cost),
        totals: TokenStatsTotals {
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_creation_tokens,
            cache_tokens,
            other_tokens,
            total_tokens,
            total_cost,
        },
        active_days,
        cache_share,
        best_day,
        heatmap_days,
        chart_days,
        agent_rows,
        model_rows,
        top_model,
        recent_sessions,
    }
}

#[cfg(test)]
mod tests {
    use nmd_protocol::token_usage::{TokenUsageStatus, TokenUsageTotals};

    use super::*;

    #[test]
    fn formats_currency_integers_and_agent_names() {
        assert_eq!(format_usd_cost(0.0), "$0.00");
        assert_eq!(format_usd_cost(0.004), "$0.004");
        assert_eq!(format_usd_cost(12.345), "$12.35");
        assert_eq!(format_integer_tokens(0), "0");
        assert_eq!(format_integer_tokens(999), "999");
        assert_eq!(format_integer_tokens(1_234_567), "1,234,567");
        assert_eq!(format_agent_display_name("claude"), "Claude Code");
        assert_eq!(format_agent_display_name("dsh"), "DeepSeek Harness");
        assert_eq!(format_agent_display_name("custom"), "Custom");
    }

    #[test]
    fn builds_view_model_for_overview_and_filtered_agent() {
        let anchor = NaiveDate::from_ymd_opt(2026, 12, 15).unwrap();

        let snapshot = TokenUsageSnapshot {
            status: TokenUsageStatus::Ok,
            range_days: 42,
            timezone: "Asia/Shanghai".to_string(),
            since_date: "2026-11-04".to_string(),
            daily: vec![
                TokenUsageDayEntry {
                    date: "2026-12-14".to_string(),
                    input_tokens: 1_000,
                    output_tokens: 500,
                    cache_creation_tokens: 0,
                    cache_read_tokens: 500,
                    total_tokens: 2_000,
                    total_cost: 0.20,
                    agents: vec![TokenUsageAgentBreakdown {
                        agent: "codex".to_string(),
                        input_tokens: 1_000,
                        output_tokens: 500,
                        cache_creation_tokens: 0,
                        cache_read_tokens: 500,
                        total_tokens: 2_000,
                        total_cost: 0.20,
                        models_used: vec!["gpt-5".to_string()],
                        model_breakdowns: vec![TokenUsageModelBreakdown {
                            model_name: "gpt-5".to_string(),
                            input_tokens: 1_000,
                            output_tokens: 500,
                            cache_creation_tokens: 0,
                            cache_read_tokens: 500,
                            total_tokens: 2_000,
                            cost: 0.20,
                        }],
                    }],
                    models_used: vec!["gpt-5".to_string()],
                    model_breakdowns: vec![TokenUsageModelBreakdown {
                        model_name: "gpt-5".to_string(),
                        input_tokens: 1_000,
                        output_tokens: 500,
                        cache_creation_tokens: 0,
                        cache_read_tokens: 500,
                        total_tokens: 2_000,
                        cost: 0.20,
                    }],
                },
                TokenUsageDayEntry {
                    date: "2026-12-15".to_string(),
                    input_tokens: 4_000,
                    output_tokens: 2_000,
                    cache_creation_tokens: 1_000,
                    cache_read_tokens: 3_000,
                    total_tokens: 10_000,
                    total_cost: 1.00,
                    agents: vec![TokenUsageAgentBreakdown {
                        agent: "claude".to_string(),
                        input_tokens: 4_000,
                        output_tokens: 2_000,
                        cache_creation_tokens: 1_000,
                        cache_read_tokens: 3_000,
                        total_tokens: 10_000,
                        total_cost: 1.00,
                        models_used: vec!["claude-sonnet-4-5".to_string()],
                        model_breakdowns: vec![TokenUsageModelBreakdown {
                            model_name: "claude-sonnet-4-5".to_string(),
                            input_tokens: 4_000,
                            output_tokens: 2_000,
                            cache_creation_tokens: 1_000,
                            cache_read_tokens: 3_000,
                            total_tokens: 10_000,
                            cost: 1.00,
                        }],
                    }],
                    models_used: vec!["claude-sonnet-4-5".to_string()],
                    model_breakdowns: vec![TokenUsageModelBreakdown {
                        model_name: "claude-sonnet-4-5".to_string(),
                        input_tokens: 4_000,
                        output_tokens: 2_000,
                        cache_creation_tokens: 1_000,
                        cache_read_tokens: 3_000,
                        total_tokens: 10_000,
                        cost: 1.00,
                    }],
                },
            ],
            totals: TokenUsageTotals {
                input_tokens: 5_000,
                output_tokens: 2_500,
                cache_creation_tokens: 1_000,
                cache_read_tokens: 3_500,
                total_tokens: 12_000,
                total_cost: 1.20,
            },
            sessions: vec![
                TokenUsageSessionEntry {
                    session_id: "s1".to_string(),
                    agent: "claude".to_string(),
                    last_activity_at: Some("2026-12-15T10:00:00Z".to_string()),
                    total_tokens: 10_000,
                    ..TokenUsageSessionEntry::default()
                },
                TokenUsageSessionEntry {
                    session_id: "s2".to_string(),
                    agent: "codex".to_string(),
                    last_activity_at: Some("2026-12-14T10:00:00Z".to_string()),
                    total_tokens: 2_000,
                    ..TokenUsageSessionEntry::default()
                },
            ],
            sessions_loaded: true,
            checked_at_ms: 1_765_800_000_000,
            updated_at_ms: Some(1_765_800_000_000),
            unavailable_reason: None,
            error: None,
            retry_at_ms: None,
        };

        let overview = build_token_stats_view_model(&snapshot, 7, "all", anchor);

        assert_eq!(overview.totals.total_tokens, 12_000);
        assert_eq!(overview.today_tokens, 10_000);
        assert_eq!(overview.active_days, 2);
        assert_eq!(overview.heatmap_days.len(), 7);
        assert_eq!(overview.chart_days.len(), 7);
        assert_eq!(overview.agent_rows.len(), 2);
        assert_eq!(overview.agent_rows[0].agent, "claude");
        assert_eq!(overview.top_model.as_deref(), Some("claude-sonnet-4-5"));
        assert_eq!(overview.recent_sessions.len(), 2);
        assert_eq!(
            overview.best_day.as_ref().map(|d| d.date.as_str()),
            Some("2026-12-15")
        );

        let codex_only = build_token_stats_view_model(&snapshot, 7, "codex", anchor);

        assert_eq!(codex_only.effective_agent, "codex");
        assert_eq!(codex_only.totals.total_tokens, 2_000);
        assert_eq!(codex_only.today_tokens, 0);
        assert_eq!(codex_only.active_days, 1);
        assert_eq!(codex_only.recent_sessions.len(), 1);
        assert_eq!(codex_only.recent_sessions[0].session_id, "s2");

        let today_only = build_token_stats_view_model(&snapshot, 1, "all", anchor);

        assert_eq!(today_only.totals.total_tokens, 10_000);
        assert_eq!(today_only.today_tokens, 10_000);
        assert_eq!(today_only.active_days, 1);
        assert_eq!(today_only.heatmap_days.len(), 1);
        assert_eq!(today_only.chart_days.len(), 1);
        assert_eq!(today_only.agent_rows.len(), 1);
        assert_eq!(today_only.agent_rows[0].agent, "claude");
        assert_eq!(today_only.model_rows.len(), 1);
        assert_eq!(today_only.top_model.as_deref(), Some("claude-sonnet-4-5"));
        assert_eq!(today_only.recent_sessions.len(), 1);
        assert_eq!(today_only.recent_sessions[0].session_id, "s1");

        // Filtering by an agent inactive today falls back to Overview ("all") for today's view.
        let codex_today = build_token_stats_view_model(&snapshot, 1, "codex", anchor);

        assert_eq!(codex_today.effective_agent, "all");
        assert_eq!(codex_today.totals.total_tokens, 10_000);
    }
}
