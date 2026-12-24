//! Calendar period math, localized labels, intensity bucketing, and Markdown recap export.

use chrono::{Datelike, Days, Local, NaiveDate, NaiveDateTime, NaiveTime, TimeZone};
use gpui::{App, SharedString};
use nmd_base::format::{format_compact_tokens, format_elapsed_duration_ms, format_integer_grouped};
use nmd_i18n::{ResolvedLocale, tr};
use nmd_protocol::chat::ToolCallType;
use nmd_protocol::chat_recap::{
    ChatRecapSnapshot, RecapBucketPoint, RecapBucketRange, RecapGranularity, compute_delta_percent,
};

use crate::views::token_stats_helpers::format_short_date_label;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct RecapPeriodWindow {
    pub(super) start_date: NaiveDate,
    pub(super) end_date_inclusive: NaiveDate,
    pub(super) start_ms: u64,
    pub(super) end_ms: u64,
    pub(super) prev_start_ms: u64,
    pub(super) prev_end_ms: u64,
    pub(super) buckets: Vec<RecapBucketRange>,
}

fn local_datetime_to_utc_ms(dt: NaiveDateTime) -> u64 {
    let resolved = Local
        .from_local_datetime(&dt)
        .earliest()
        .or_else(|| Local.from_local_datetime(&dt).latest())
        .unwrap_or_else(|| {
            // Fall back across a spring-forward DST gap by advancing one hour.
            let shifted = dt + chrono::Duration::hours(1);

            Local
                .from_local_datetime(&shifted)
                .earliest()
                .unwrap_or_else(Local::now)
        });

    resolved.timestamp_millis().max(0) as u64
}

fn local_day_start_ms(date: NaiveDate) -> u64 {
    local_datetime_to_utc_ms(date.and_time(NaiveTime::MIN))
}

fn next_day(date: NaiveDate) -> NaiveDate {
    date.checked_add_days(Days::new(1)).unwrap_or(date)
}

fn prev_days(date: NaiveDate, days: u64) -> NaiveDate {
    date.checked_sub_days(Days::new(days)).unwrap_or(date)
}

fn start_of_iso_week(date: NaiveDate) -> NaiveDate {
    let offset = u64::from(date.weekday().num_days_from_monday());

    prev_days(date, offset)
}

fn start_of_month(date: NaiveDate) -> NaiveDate {
    NaiveDate::from_ymd_opt(date.year(), date.month(), 1).unwrap_or(date)
}

fn add_calendar_months(date: NaiveDate, delta_months: i32) -> NaiveDate {
    let total_months = date.year() * 12 + (date.month() as i32 - 1) + delta_months;
    let year = total_months.div_euclid(12);
    let month = (total_months.rem_euclid(12) + 1) as u32;

    NaiveDate::from_ymd_opt(year, month, 1).unwrap_or(date)
}

fn weekday_short_label(date: NaiveDate, locale: ResolvedLocale) -> String {
    match locale {
        ResolvedLocale::ZhCn => match date.weekday() {
            chrono::Weekday::Mon => "周一",
            chrono::Weekday::Tue => "周二",
            chrono::Weekday::Wed => "周三",
            chrono::Weekday::Thu => "周四",
            chrono::Weekday::Fri => "周五",
            chrono::Weekday::Sat => "周六",
            chrono::Weekday::Sun => "周日",
        }
        .to_string(),
        ResolvedLocale::En => date.format("%a").to_string(),
    }
}

/// Computes local-timezone period boundaries, previous comparison boundaries, and hourly/daily
/// chart buckets for `(granularity, anchor)`.
pub(super) fn build_period_window(
    granularity: RecapGranularity,
    anchor: NaiveDate,
    locale: ResolvedLocale,
) -> RecapPeriodWindow {
    match granularity {
        RecapGranularity::Day => {
            let start_date = anchor;
            let end_date_exclusive = next_day(start_date);
            let prev_start_date = prev_days(start_date, 1);

            let start_ms = local_day_start_ms(start_date);
            let end_ms = local_day_start_ms(end_date_exclusive);
            let prev_start_ms = local_day_start_ms(prev_start_date);
            let prev_end_ms = start_ms;

            let mut buckets = Vec::with_capacity(24);

            for hour in 0u32..24u32 {
                let b_start =
                    if hour == 0 {
                        start_ms
                    } else {
                        local_datetime_to_utc_ms(start_date.and_time(
                            NaiveTime::from_hms_opt(hour, 0, 0).unwrap_or(NaiveTime::MIN),
                        ))
                    };

                let b_end = if hour == 23 {
                    end_ms
                } else {
                    local_datetime_to_utc_ms(start_date.and_time(
                        NaiveTime::from_hms_opt(hour + 1, 0, 0).unwrap_or(NaiveTime::MIN),
                    ))
                };

                buckets.push(RecapBucketRange {
                    key: format!("{hour:02}"),
                    label: format!("{hour:02}"),
                    start_ms: b_start,
                    end_ms: b_end.max(b_start),
                });
            }

            RecapPeriodWindow {
                start_date,
                end_date_inclusive: start_date,
                start_ms,
                end_ms,
                prev_start_ms,
                prev_end_ms,
                buckets,
            }
        }
        RecapGranularity::Week => {
            let start_date = start_of_iso_week(anchor);

            let end_date_exclusive = start_date
                .checked_add_days(Days::new(7))
                .unwrap_or(start_date);

            let end_date_inclusive = prev_days(end_date_exclusive, 1);
            let prev_start_date = prev_days(start_date, 7);

            let start_ms = local_day_start_ms(start_date);
            let end_ms = local_day_start_ms(end_date_exclusive);
            let prev_start_ms = local_day_start_ms(prev_start_date);
            let prev_end_ms = start_ms;

            let mut buckets = Vec::with_capacity(7);

            for offset in 0u64..7u64 {
                let day = start_date
                    .checked_add_days(Days::new(offset))
                    .unwrap_or(start_date);

                let b_start = local_day_start_ms(day);
                let b_end = local_day_start_ms(next_day(day));

                buckets.push(RecapBucketRange {
                    key: day.format("%Y-%m-%d").to_string(),
                    label: weekday_short_label(day, locale),
                    start_ms: b_start,
                    end_ms: b_end.max(b_start),
                });
            }

            RecapPeriodWindow {
                start_date,
                end_date_inclusive,
                start_ms,
                end_ms,
                prev_start_ms,
                prev_end_ms,
                buckets,
            }
        }
        RecapGranularity::Month => {
            let start_date = start_of_month(anchor);
            let end_date_exclusive = add_calendar_months(start_date, 1);
            let end_date_inclusive = prev_days(end_date_exclusive, 1);
            let prev_start_date = add_calendar_months(start_date, -1);

            let start_ms = local_day_start_ms(start_date);
            let end_ms = local_day_start_ms(end_date_exclusive);
            let prev_start_ms = local_day_start_ms(prev_start_date);
            let prev_end_ms = start_ms;

            let mut buckets = Vec::with_capacity(31);
            let mut cursor = start_date;

            while cursor < end_date_exclusive {
                let next = next_day(cursor);
                let b_start = local_day_start_ms(cursor);
                let b_end = local_day_start_ms(next);

                buckets.push(RecapBucketRange {
                    key: cursor.format("%Y-%m-%d").to_string(),
                    label: cursor.day().to_string(),
                    start_ms: b_start,
                    end_ms: b_end.max(b_start),
                });

                if next == cursor {
                    break;
                }

                cursor = next;
            }

            RecapPeriodWindow {
                start_date,
                end_date_inclusive,
                start_ms,
                end_ms,
                prev_start_ms,
                prev_end_ms,
                buckets,
            }
        }
    }
}

pub(super) fn shift_anchor_date(
    granularity: RecapGranularity,
    anchor: NaiveDate,
    delta: i32,
) -> NaiveDate {
    if delta == 0 {
        return anchor;
    }

    match granularity {
        RecapGranularity::Day => {
            if delta > 0 {
                anchor
                    .checked_add_days(Days::new(delta as u64))
                    .unwrap_or(anchor)
            } else {
                prev_days(anchor, delta.unsigned_abs() as u64)
            }
        }
        RecapGranularity::Week => {
            let days = u64::from(delta.unsigned_abs()) * 7;

            if delta > 0 {
                anchor.checked_add_days(Days::new(days)).unwrap_or(anchor)
            } else {
                prev_days(anchor, days)
            }
        }
        RecapGranularity::Month => add_calendar_months(start_of_month(anchor), delta),
    }
}

pub(super) fn period_start_date(granularity: RecapGranularity, date: NaiveDate) -> NaiveDate {
    match granularity {
        RecapGranularity::Day => date,
        RecapGranularity::Week => start_of_iso_week(date),
        RecapGranularity::Month => start_of_month(date),
    }
}

pub(super) fn is_current_period(
    granularity: RecapGranularity,
    anchor: NaiveDate,
    today: NaiveDate,
) -> bool {
    period_start_date(granularity, anchor) == period_start_date(granularity, today)
}

pub(super) fn can_step_next(
    granularity: RecapGranularity,
    anchor: NaiveDate,
    today: NaiveDate,
) -> bool {
    period_start_date(granularity, anchor) < period_start_date(granularity, today)
}

pub(super) fn period_date_bounds(
    granularity: RecapGranularity,
    anchor: NaiveDate,
) -> (NaiveDate, NaiveDate) {
    match granularity {
        RecapGranularity::Day => (anchor, anchor),
        RecapGranularity::Week => {
            let start = start_of_iso_week(anchor);
            let end = start.checked_add_days(Days::new(6)).unwrap_or(start);

            (start, end)
        }
        RecapGranularity::Month => {
            let start = start_of_month(anchor);
            let end = prev_days(add_calendar_months(start, 1), 1);

            (start, end)
        }
    }
}

pub(super) fn format_period_title(
    granularity: RecapGranularity,
    anchor: NaiveDate,
    locale: ResolvedLocale,
) -> String {
    let (start_date, end_date_inclusive) = period_date_bounds(granularity, anchor);

    match granularity {
        RecapGranularity::Day => match locale {
            ResolvedLocale::ZhCn => format!(
                "{}年{}月{}日 ({})",
                start_date.year(),
                start_date.month(),
                start_date.day(),
                weekday_short_label(start_date, locale)
            ),
            ResolvedLocale::En => start_date.format("%a, %b %-d, %Y").to_string(),
        },
        RecapGranularity::Week => {
            let iso_week = start_date.iso_week();

            match locale {
                ResolvedLocale::ZhCn => format!(
                    "{}年第{}周 · {}月{}日–{}月{}日",
                    iso_week.year(),
                    iso_week.week(),
                    start_date.month(),
                    start_date.day(),
                    end_date_inclusive.month(),
                    end_date_inclusive.day(),
                ),
                ResolvedLocale::En => format!(
                    "W{} · {} – {}",
                    iso_week.week(),
                    start_date.format("%b %-d"),
                    end_date_inclusive.format("%b %-d, %Y"),
                ),
            }
        }
        RecapGranularity::Month => match locale {
            ResolvedLocale::ZhCn => format!("{}年{}月", start_date.year(), start_date.month()),
            ResolvedLocale::En => start_date.format("%B %Y").to_string(),
        },
    }
}

pub(super) fn format_delta_badge(current: u64, previous: u64) -> Option<(String, i32)> {
    let pct = compute_delta_percent(current, previous)?;

    let text = if pct > 0 {
        format!("+{pct}%")
    } else {
        format!("{pct}%")
    };

    Some((text, pct))
}

pub(super) fn format_peak_bucket_label(
    granularity: RecapGranularity,
    bucket: &RecapBucketPoint,
    locale: ResolvedLocale,
) -> String {
    match granularity {
        RecapGranularity::Day => format!("{}:00", bucket.key),
        RecapGranularity::Week | RecapGranularity::Month => {
            format_short_date_label(&bucket.key, locale)
        }
    }
}

pub(super) fn tool_type_label(tool_type: ToolCallType, cx: &App) -> SharedString {
    match tool_type {
        ToolCallType::Read => tr!(cx, "chat_recap.tool_type_read"),
        ToolCallType::Edit => tr!(cx, "chat_recap.tool_type_edit"),
        ToolCallType::Delete => tr!(cx, "chat_recap.tool_type_delete"),
        ToolCallType::Move => tr!(cx, "chat_recap.tool_type_move"),
        ToolCallType::Search => tr!(cx, "chat_recap.tool_type_search"),
        ToolCallType::Execute => tr!(cx, "chat_recap.tool_type_execute"),
        ToolCallType::Think => tr!(cx, "chat_recap.tool_type_think"),
        ToolCallType::Fetch => tr!(cx, "chat_recap.tool_type_fetch"),
        ToolCallType::SwitchMode => tr!(cx, "chat_recap.tool_type_switch_mode"),
        ToolCallType::Other => tr!(cx, "chat_recap.tool_type_other"),
    }
}

/// Formats a compact, shareable Markdown summary of the currently viewed Chat Recap period.
pub(super) fn build_markdown_recap(
    snapshot: &ChatRecapSnapshot,
    period_title: &str,
    locale: ResolvedLocale,
) -> String {
    let s = &snapshot.summary;
    let is_zh = matches!(locale, ResolvedLocale::ZhCn);

    let mut lines = Vec::new();

    if is_zh {
        lines.push(format!("## 聊天回顾 · {period_title}"));
    } else {
        lines.push(format!("## Chat Recap · {period_title}"));
    }

    lines.push(String::new());

    if is_zh {
        lines.push(format!(
            "- **Prompt 次数**：{}",
            format_integer_grouped(s.prompt_count)
        ));

        let tools_per_prompt = s
            .tools_per_prompt()
            .map(|r| format!("（均 {r:.1} 次/轮）"))
            .unwrap_or_default();

        lines.push(format!(
            "- **Tool Call 次数**：{}{tools_per_prompt}",
            format_integer_grouped(s.tool_call_count)
        ));

        lines.push(format!(
            "- **活跃会话数**：{}（新建 {}）",
            format_integer_grouped(s.active_session_count),
            format_integer_grouped(s.new_session_count)
        ));

        if let Some(top) = snapshot.top_harness() {
            lines.push(format!(
                "- **最常用 Harness**：{}（{} Prompts / {} 会话）",
                top.name,
                format_integer_grouped(top.prompt_count),
                format_integer_grouped(top.session_count)
            ));
        }

        let ratio = s
            .output_input_ratio()
            .map(|r| format!("（输出/输入 {r:.1}×）"))
            .unwrap_or_default();

        lines.push(format!(
            "- **文字规模**：输入 {} 字 · 输出 {} 字{ratio}",
            format_compact_tokens(s.input_chars),
            format_compact_tokens(s.output_chars)
        ));

        if s.thought_chars > 0 {
            lines.push(format!(
                "- **模型思考字数**：{} 字",
                format_compact_tokens(s.thought_chars)
            ));
        }

        if s.total_diff_lines() > 0 {
            lines.push(format!(
                "- **代码变更**：+{} / -{} 行",
                format_integer_grouped(s.diff_added_lines),
                format_integer_grouped(s.diff_deleted_lines)
            ));
        }

        if s.total_turn_duration_ms > 0 {
            lines.push(format!(
                "- **AI 累计响应耗时**：{}",
                format_elapsed_duration_ms(s.total_turn_duration_ms)
            ));
        }

        if !snapshot.workspaces.is_empty() {
            let top_ws: Vec<String> = snapshot
                .workspaces
                .iter()
                .take(3)
                .map(|ws| format!("{} ({} Prompts)", ws.name, ws.prompt_count))
                .collect();

            lines.push(format!("- **主要工作区**：{}", top_ws.join("、")));
        }
    } else {
        lines.push(format!(
            "- **Prompts**: {}",
            format_integer_grouped(s.prompt_count)
        ));

        let tools_per_prompt = s
            .tools_per_prompt()
            .map(|r| format!(" ({r:.1}/prompt)"))
            .unwrap_or_default();

        lines.push(format!(
            "- **Tool Calls**: {}{tools_per_prompt}",
            format_integer_grouped(s.tool_call_count)
        ));

        lines.push(format!(
            "- **Active Sessions**: {} ({} new)",
            format_integer_grouped(s.active_session_count),
            format_integer_grouped(s.new_session_count)
        ));

        if let Some(top) = snapshot.top_harness() {
            lines.push(format!(
                "- **Top Harness**: {} ({} prompts / {} sessions)",
                top.name,
                format_integer_grouped(top.prompt_count),
                format_integer_grouped(top.session_count)
            ));
        }

        let ratio = s
            .output_input_ratio()
            .map(|r| format!(" ({r:.1}x output/input)"))
            .unwrap_or_default();

        lines.push(format!(
            "- **Text Volume**: {} input · {} output chars{ratio}",
            format_compact_tokens(s.input_chars),
            format_compact_tokens(s.output_chars)
        ));

        if s.thought_chars > 0 {
            lines.push(format!(
                "- **Thinking Text**: {} chars",
                format_compact_tokens(s.thought_chars)
            ));
        }

        if s.total_diff_lines() > 0 {
            lines.push(format!(
                "- **Code Diffs**: +{} / -{} lines",
                format_integer_grouped(s.diff_added_lines),
                format_integer_grouped(s.diff_deleted_lines)
            ));
        }

        if s.total_turn_duration_ms > 0 {
            lines.push(format!(
                "- **AI Turn Time**: {}",
                format_elapsed_duration_ms(s.total_turn_duration_ms)
            ));
        }

        if !snapshot.workspaces.is_empty() {
            let top_ws: Vec<String> = snapshot
                .workspaces
                .iter()
                .take(3)
                .map(|ws| format!("{} ({} prompts)", ws.name, ws.prompt_count))
                .collect();

            lines.push(format!("- **Top Workspaces**: {}", top_ws.join(", ")));
        }
    }

    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use nmd_protocol::chat_recap::{RecapCoreSummary, RecapHarnessRow};
    use nmd_protocol::provider::ProviderType;

    use super::*;

    #[test]
    fn builds_day_week_and_month_windows_with_correct_bucket_counts() {
        let anchor = NaiveDate::from_ymd_opt(2026, 12, 24).unwrap();

        let day = build_period_window(RecapGranularity::Day, anchor, ResolvedLocale::En);

        assert_eq!(day.buckets.len(), 24);
        assert_eq!(day.start_date, anchor);
        assert_eq!(day.end_date_inclusive, anchor);
        assert!(day.end_ms > day.start_ms);
        assert_eq!(day.prev_end_ms, day.start_ms);

        let week = build_period_window(RecapGranularity::Week, anchor, ResolvedLocale::En);

        assert_eq!(week.buckets.len(), 7);
        assert_eq!(
            week.start_date,
            NaiveDate::from_ymd_opt(2026, 12, 21).unwrap()
        );
        assert_eq!(
            week.end_date_inclusive,
            NaiveDate::from_ymd_opt(2026, 12, 27).unwrap()
        );

        let feb_leap = NaiveDate::from_ymd_opt(2024, 2, 15).unwrap();
        let month = build_period_window(RecapGranularity::Month, feb_leap, ResolvedLocale::En);

        assert_eq!(month.buckets.len(), 29);
        assert_eq!(
            month.start_date,
            NaiveDate::from_ymd_opt(2024, 2, 1).unwrap()
        );
        assert_eq!(
            month.end_date_inclusive,
            NaiveDate::from_ymd_opt(2024, 2, 29).unwrap()
        );
    }

    #[test]
    fn shifts_months_across_year_boundaries() {
        let jan = NaiveDate::from_ymd_opt(2026, 1, 31).unwrap();
        let prev = shift_anchor_date(RecapGranularity::Month, jan, -1);

        assert_eq!(prev, NaiveDate::from_ymd_opt(2025, 12, 1).unwrap());

        let next = shift_anchor_date(RecapGranularity::Month, prev, 1);

        assert_eq!(next, NaiveDate::from_ymd_opt(2026, 1, 1).unwrap());
    }

    #[test]
    fn generates_markdown_recap_for_en_and_zh() {
        let snap = ChatRecapSnapshot {
            granularity: RecapGranularity::Week,
            summary: RecapCoreSummary {
                prompt_count: 42,
                tool_call_count: 126,
                active_session_count: 9,
                new_session_count: 5,
                input_chars: 6_500,
                output_chars: 78_000,
                thought_chars: 12_000,
                diff_added_lines: 420,
                diff_deleted_lines: 110,
                total_turn_duration_ms: 95_000,
                ..RecapCoreSummary::default()
            },
            harnesses: vec![RecapHarnessRow {
                filter_key: "provider:claude".to_string(),
                provider_id: None,
                provider_type: ProviderType::Claude,
                name: "Claude Code".to_string(),
                icon_key: "claude".to_string(),
                prompt_count: 30,
                tool_call_count: 90,
                session_count: 6,
                input_chars: 4_000,
                output_chars: 50_000,
                top_model: None,
            }],
            ..ChatRecapSnapshot::default()
        };

        let zh = build_markdown_recap(&snap, "2026年第52周", ResolvedLocale::ZhCn);

        assert!(zh.contains("聊天回顾"));
        assert!(zh.contains("Claude Code"));
        assert!(zh.contains("+420 / -110"));

        let en = build_markdown_recap(&snap, "W52", ResolvedLocale::En);

        assert!(en.contains("Chat Recap"));
        assert!(en.contains("Claude Code"));
        assert!(en.contains("+420 / -110"));
    }
}
